//! The upload queue of `bucket.import`: originals waiting in this computer's folder of pending uploads
//! ([`super::pending`]) are put in their bucket in the background by [`lightcraft_bucket_upload`], at most [`PARALLEL`]
//! at once, with one cancellable `bucketUpload` row (bytes) on the activity stack while any is going. Only a verified
//! upload ends an original's wait: its file then goes into the cache of originals as an ordinary, evictable file. When
//! every file of an import is in the bucket its manifest is written.
//!
//! The queue keeps nothing of its own on disk: what waits is what the folder's records say, read again when a library
//! opens (uploads resume after a restart or a crash), and each record names its bucket and the credentials profiles
//! that reach it on this computer, so an upload doesn't depend on which library is open. Several processes (the app,
//! the CLI, an MCP session) can share the folder: each original is uploaded by the one that holds its lock, and the
//! others report it as `elsewhere`.
//!
//! Nothing here deletes an object, and undoing an import doesn't stop or undo its uploads.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_bucket::{Error, ObjectMeta, PutOptions, PutResult, Sha256Source};
use lightcraft_bucket_upload::{Done, Hashed, Options, Outcome, Reader, Source, UploadError, Uploader, Writer, hash_file};
use serde::Serialize;

use super::pending::{BatchRecord, DoneRecord, Item};
use super::store::sanitize;
use super::{BucketRef, BucketStore, Destination, Location, ObjectStore, UploadQueue};
use crate::activity::{Activity, Cancel, TaskGuard, Unit};

/// Files uploaded at once.
pub const PARALLEL: usize = 4;

/// After a manifest couldn't be written, the next try waits this long.
const MANIFEST_BACKOFF: Duration = Duration::from_secs(30);

/// Where one upload is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum JobState {
    /// Waiting for a free worker.
    Queued,
    /// Being uploaded (bytes).
    Uploading { done: u64, total: u64 },
    /// Can't start on this computer now (no write profile, a bucket that doesn't match its record): `reason`.
    Waiting { reason: String },
    /// Another process on this computer (the app, the CLI, an MCP session) is uploading it.
    Elsewhere,
    /// Tried and failed: `error`. `bucket.uploads` with `retry` tries again.
    Failed { error: String },
    /// Stopped from its activity row: tried again with `retry` or when the library opens.
    Cancelled,
}

struct Job {
    item: Item,
    /// Its catalog path (`item.record.path()`, kept: looked up for every photo the grid draws).
    path: String,
    state: JobState,
}

impl Job {
    fn new(item: Item) -> Job {
        Job { path: item.record.path(), item, state: JobState::Queued }
    }
}

/// What an import's files came to, once every one of them was in the bucket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchReport {
    pub batch: String,
    pub uploaded: usize,
    pub skipped: usize,
    /// The manifest's key when one was written (none when nothing was sent).
    pub manifest: Option<String>,
    pub manifest_error: Option<String>,
}

/// The row on the activity stack while uploads run.
struct Row {
    guard: TaskGuard,
    cancel: Arc<AtomicBool>,
    total: u64,
    finished: u64,
}

#[derive(Default)]
struct State {
    /// By the original's id in the folder of pending uploads (two originals may have one catalog path: the same key
    /// in two buckets that two libraries both call by one reference id).
    jobs: BTreeMap<String, Job>,
    /// No manifest is tried before this (one failed: the bucket may be offline).
    manifests_after: Option<Instant>,
    /// A thread is writing manifests.
    manifesting: bool,
    reports: Vec<BatchReport>,
    workers: usize,
    /// Manifests being written (a wait isn't over until they are).
    writing: usize,
    row: Option<Row>,
}

impl State {
    /// Bytes done of the row's total.
    fn row_progress(&self) -> (u64, u64) {
        let Some(row) = &self.row else { return (0, 0) };
        let active: u64 = self.jobs.values().map(|j| if let JobState::Uploading { done, .. } = j.state { done } else { 0 }).sum();
        (row.finished.saturating_add(active), row.total)
    }

    fn show_progress(&self) {
        if let Some(row) = &self.row {
            let (done, total) = self.row_progress();
            row.guard.progress(done, total);
        }
    }
}

struct Inner {
    store: Arc<BucketStore>,
    activity: Activity,
    state: Mutex<State>,
    changed: Condvar,
}

/// The upload queue. Cheap to clone; registered with the store ([`BucketStore::register_upload_queue`]) so
/// `bucket.status` sees `uploading`.
#[derive(Clone)]
pub struct Uploads {
    inner: Arc<Inner>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The engine's object store as the uploader's writer and reader.
struct Store(Arc<dyn ObjectStore>);

impl Writer for Store {
    fn put(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error> {
        self.0.put_file(key, src, opts)
    }
}

impl Reader for Store {
    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error> {
        self.0.head(key)
    }

    fn get_range(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        self.0.get_range_if_match(key, etag, offset, len)
    }
}

/// Why an upload didn't happen.
enum NotDone {
    Waiting(String),
    Elsewhere,
    /// Another process finished it.
    Gone,
    /// An import is still deciding whether it keeps it: queued again once it has.
    Staging,
    Failed(String),
    Cancelled,
}

/// The reference an upload or manifest goes through: the profiles its record names, with its bucket as the record has
/// it (checked against the profiles when the client is made), else the open library's reference of that id.
fn reference_of(
    store: &BucketStore,
    id: &str,
    destination: Option<&Destination>,
    read: Option<&str>,
    write: Option<&str>,
    prefix: &str,
) -> Result<BucketRef, String> {
    match (destination, read.filter(|r| !r.trim().is_empty())) {
        (Some(d), Some(read)) => Ok(BucketRef {
            id: id.to_string(),
            provider: d.provider.clone(),
            endpoint: Some(d.endpoint.clone()),
            region: None,
            bucket: d.bucket.clone(),
            prefix: prefix.to_string(),
            read_profile: read.to_string(),
            write_profile: write.map(str::to_string),
        }),
        _ => store.reference(id).ok_or_else(|| format!("the library has no bucket reference '{id}' (open the library it was imported into)")),
    }
}

impl Uploads {
    pub fn new(store: Arc<BucketStore>, activity: Activity) -> Uploads {
        Uploads { inner: Arc::new(Inner { store, activity, state: Mutex::new(State::default()), changed: Condvar::new() }) }
    }

    /// Read the folder of pending uploads again, queue every original waiting there that the queue didn't have, and
    /// start: after a library opened or its references changed (`again`: failed, cancelled and waiting uploads are
    /// tried again too), or to see what other processes added or finished. No request is made here (manifests due are
    /// written on a thread of their own), so any thread may call it.
    pub fn reload(&self, again: bool) {
        self.inner.store.rescan_pending();
        let (items, _) = self.inner.store.pending_items();
        let dir = self.inner.store.pending_dir();
        // (an original an import is still deciding about isn't uploaded yet: queued when the import keeps it)
        let items: Vec<Item> = items.into_iter().filter(|i| dir.as_ref().is_none_or(|d| d.uploadable(i))).collect();
        // (when the folder can't be read, what was read before stays queued)
        let unreadable = self.inner.store.pending_unreadable().is_some();
        {
            let mut st = lock(&self.inner.state);
            let ids: std::collections::HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
            st.jobs.retain(|id, j| unreadable || ids.contains(id.as_str()) || matches!(j.state, JobState::Uploading { .. }));
            for item in items {
                match st.jobs.get_mut(&item.id) {
                    Some(j) if matches!(j.state, JobState::Uploading { .. }) => {}
                    Some(j) => {
                        if again || j.state == JobState::Elsewhere {
                            j.state = JobState::Queued;
                        }
                        j.path = item.record.path();
                        j.item = item;
                    }
                    None => {
                        if let Some(row) = st.row.as_mut() {
                            row.total = row.total.saturating_add(item.record.size);
                        }
                        st.jobs.insert(item.id.clone(), Job::new(item));
                    }
                }
            }
        }
        self.start();
        self.manifests_later();
    }

    /// Queue the uploads of originals an import just kept (they are in the folder already: this only starts them
    /// sooner), and write the manifests of imports now complete (on a thread).
    pub fn enqueue(&self, items: Vec<Item>) {
        {
            let mut st = lock(&self.inner.state);
            for item in items {
                if st.jobs.get(&item.id).is_some_and(|j| matches!(j.state, JobState::Uploading { .. })) {
                    continue;
                }
                if let Some(row) = st.row.as_mut() {
                    row.total = row.total.saturating_add(item.record.size);
                }
                st.jobs.insert(item.id.clone(), Job::new(item));
            }
        }
        self.start();
        self.manifests_later();
    }

    /// Queue again the uploads that failed, were cancelled, waited or were another process's (all, or those of
    /// `paths`).
    pub fn retry(&self, paths: Option<&[String]>) -> usize {
        let n = {
            let mut st = lock(&self.inner.state);
            let mut n = 0;
            for j in st.jobs.values_mut() {
                if paths.is_some_and(|ps| !ps.contains(&j.path)) {
                    continue;
                }
                if matches!(j.state, JobState::Failed { .. } | JobState::Cancelled | JobState::Waiting { .. } | JobState::Elsewhere) {
                    j.state = JobState::Queued;
                    n += 1;
                }
            }
            n
        };
        self.start();
        n
    }

    /// Every upload not yet done, by catalog path, with its state.
    pub fn list(&self) -> Vec<(String, Item, JobState)> {
        let mut v: Vec<_> = lock(&self.inner.state).jobs.values().map(|j| (j.path.clone(), j.item.clone(), j.state.clone())).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// What the imports whose files were all uploaded came to (this session), oldest first.
    pub fn reports(&self) -> Vec<BatchReport> {
        lock(&self.inner.state).reports.clone()
    }

    /// The state of `path`'s upload, `None` when there is none (done, or never queued).
    pub fn state_of(&self, path: &str) -> Option<JobState> {
        lock(&self.inner.state).jobs.values().find(|j| j.path == path).map(|j| j.state.clone())
    }

    /// Wait until no upload is queued or running here (of `paths` only, when given), at most `limit`; uploads another
    /// process holds are waited for too, by looking at the folder again now and then. Whether they all finished in
    /// time.
    pub fn wait(&self, paths: Option<&[String]>, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        let mut last_look = Instant::now();
        let mut st = lock(&self.inner.state);
        loop {
            let busy = st.jobs.values().any(|j| {
                paths.is_none_or(|ps| ps.contains(&j.path)) && matches!(j.state, JobState::Queued | JobState::Uploading { .. } | JobState::Elsewhere)
            });
            if !busy && st.writing == 0 {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            // (an upload another process held may be done, or free again since it stopped)
            let elsewhere = st.jobs.values().any(|j| j.state == JobState::Elsewhere);
            if elsewhere && last_look.elapsed() > Duration::from_secs(1) {
                drop(st);
                self.reload(false);
                last_look = Instant::now();
                st = lock(&self.inner.state);
                continue;
            }
            st = self.inner.changed.wait_timeout(st, left.min(Duration::from_millis(200))).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Start workers (up to [`PARALLEL`]) for the queued uploads, and the activity row.
    fn start(&self) {
        let mut st = lock(&self.inner.state);
        let queued = st.jobs.values().filter(|j| j.state == JobState::Queued).count();
        while st.workers < PARALLEL.min(queued) {
            if st.row.is_none() {
                let guard = self.inner.activity.start("bucketUpload", "Uploading originals", Cancel::Yes);
                guard.set_unit(Unit::Bytes);
                let cancel = guard.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                let total = st.jobs.values().filter(|j| j.state == JobState::Queued).map(|j| j.item.record.size).sum();
                st.row = Some(Row { guard, cancel, total, finished: 0 });
                st.show_progress();
            }
            let me = self.clone();
            match std::thread::Builder::new().name("lc-bucket-upload".into()).spawn(move || me.work()) {
                Ok(_) => st.workers += 1,
                Err(e) => {
                    log::warn!("bucket uploads: no worker thread: {e}");
                    break;
                }
            }
        }
        if st.workers == 0 {
            st.row = None;
        }
    }

    /// One worker: take queued uploads until there are none (or the row was cancelled).
    fn work(&self) {
        loop {
            let next = {
                let mut st = lock(&self.inner.state);
                let cancel = st.row.as_ref().map(|r| r.cancel.clone());
                if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                    for j in st.jobs.values_mut().filter(|j| j.state == JobState::Queued) {
                        j.state = JobState::Cancelled;
                    }
                }
                let found = st.jobs.iter_mut().find(|(_, j)| j.state == JobState::Queued).map(|(id, j)| {
                    j.state = JobState::Uploading { done: 0, total: j.item.record.size };
                    (id.clone(), j.item.clone())
                });
                match (found, cancel) {
                    (Some((path, item)), Some(cancel)) => {
                        if let Some(row) = &st.row {
                            row.guard.detail(&item.record.name);
                        }
                        Some((path, item, cancel))
                    }
                    (found, _) => {
                        // (no row: put back what was taken)
                        if let Some((path, _)) = found
                            && let Some(j) = st.jobs.get_mut(&path)
                        {
                            j.state = JobState::Queued;
                        }
                        st.workers = st.workers.saturating_sub(1);
                        if st.workers == 0 {
                            st.row = None;
                        }
                        self.inner.changed.notify_all();
                        None
                    }
                }
            };
            let Some((path, item, cancel)) = next else { return };
            let r = self.upload_one(&path, &item, &cancel);
            let ok = r.is_ok();
            self.finish(&path, &item, r);
            if ok {
                self.write_manifests();
                let mut st = lock(&self.inner.state);
                st.writing = st.writing.saturating_sub(1);
                self.inner.changed.notify_all();
            }
        }
    }

    fn finish(&self, path: &str, item: &Item, r: Result<Done, NotDone>) {
        let mut guard = lock(&self.inner.state);
        let st = &mut *guard;
        if let Some(row) = st.row.as_mut() {
            row.finished = row.finished.saturating_add(item.record.size);
        }
        let mut set = |state| {
            if let Some(j) = st.jobs.get_mut(path) {
                j.state = state;
            }
        };
        match r {
            Ok(_) => {
                st.jobs.remove(path);
                // (a wait isn't over until the manifests this may complete are written: see `work`)
                st.writing += 1;
            }
            Err(NotDone::Gone | NotDone::Staging) => {
                st.jobs.remove(path);
            }
            Err(NotDone::Waiting(reason)) => set(JobState::Waiting { reason }),
            Err(NotDone::Elsewhere) => set(JobState::Elsewhere),
            Err(NotDone::Failed(error)) => {
                log::warn!("bucket upload of {}: {error}", self.inner.store.display(&item.record.path()));
                set(JobState::Failed { error });
            }
            Err(NotDone::Cancelled) => set(JobState::Cancelled),
        }
        st.show_progress();
        self.inner.changed.notify_all();
    }

    /// Write the manifest of every import whose files are all in the bucket (each by one process: the batch is held
    /// while it is written). A manifest that fails to be written is tried again later.
    fn write_manifests(&self) {
        let Some(dir) = self.inner.store.pending_dir() else { return };
        if lock(&self.inner.state).manifests_after.is_some_and(|t| Instant::now() < t) {
            return;
        }
        for (batch, record, done) in dir.complete_batches() {
            // (not to a bucket in its offline backoff: tried again after it)
            if self.inner.store.in_backoff(&record.reference) {
                continue;
            }
            let Some(held) = dir.lock_batch(&batch) else { continue };
            lock(&self.inner.state).writing += 1;
            let report = self.write_manifest(&batch, &record, &done);
            let failed = report.manifest_error.is_some();
            {
                let mut st = lock(&self.inner.state);
                st.reports.push(report);
                st.writing = st.writing.saturating_sub(1);
                self.inner.changed.notify_all();
            }
            if failed {
                drop(held);
                lock(&self.inner.state).manifests_after = Some(Instant::now() + MANIFEST_BACKOFF);
                break;
            } else {
                dir.close_batch(&batch, Some(held));
            }
        }
    }

    /// [`Self::write_manifests`] on a thread of its own (one at a time); a wait counts it as work in progress.
    fn manifests_later(&self) {
        {
            let mut st = lock(&self.inner.state);
            if st.manifesting || st.manifests_after.is_some_and(|t| Instant::now() < t) {
                return;
            }
            st.manifesting = true;
            st.writing += 1;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("lc-bucket-manifests".into()).spawn(move || {
            me.write_manifests();
            let mut st = lock(&me.inner.state);
            st.manifesting = false;
            st.writing = st.writing.saturating_sub(1);
            me.inner.changed.notify_all();
        });
        if let Err(e) = spawned {
            log::warn!("bucket uploads: no thread for manifests: {e}");
            let mut st = lock(&self.inner.state);
            st.manifesting = false;
            st.writing = st.writing.saturating_sub(1);
        }
    }

    /// The manifest of a finished import (when it sent something).
    fn write_manifest(&self, id: &str, batch: &BatchRecord, done: &[DoneRecord]) -> BatchReport {
        let uploaded = done.iter().filter(|d| d.uploaded).count();
        let mut report = BatchReport { batch: id.to_string(), uploaded, skipped: done.len() - uploaded, manifest: None, manifest_error: None };
        if uploaded == 0 {
            return report;
        }
        let files: Vec<Done> = done
            .iter()
            .map(|d| Done {
                key: d.key.clone(),
                name: d.name.clone(),
                size: d.size,
                sha256: d.sha256.clone(),
                captured: d.captured.clone(),
                outcome: if d.uploaded { Outcome::Uploaded } else { Outcome::Skipped },
                etag: None,
                verified: true,
                md5_checked: false,
                check: lightcraft_bucket_upload::Check::SizeOnly,
            })
            .collect();
        let store = &self.inner.store;
        let made = reference_of(
            store,
            &batch.reference,
            batch.destination.as_ref(),
            batch.read_profile.as_deref(),
            batch.write_profile.as_deref(),
            &batch.prefix,
        )
        .and_then(|r| {
            let w = store.writer(&r)?;
            let rd = store.client_for(&r)?;
            check_destination(batch.destination.clone(), w.destination().map_err(|e| sanitize(&e.to_string())), &r)?;
            check_destination(batch.destination.clone(), rd.destination().map_err(|e| sanitize(&e.to_string())), &r)?;
            let (w, rd) = (Store(w), Store(rd));
            let up = self.uploader(&r, &w, &rd).map_err(|e| e.to_string())?;
            up.write_manifest(&files, &AtomicBool::new(false)).map_err(|e| sanitize(&e.to_string()))
        });
        match made {
            Ok(key) => report.manifest = Some(key),
            Err(e) => {
                log::warn!("bucket uploads: the manifest of import {id}: {e}");
                report.manifest_error = Some(e);
            }
        }
        report
    }

    fn uploader<'a>(&self, r: &BucketRef, w: &'a Store, rd: &'a Store) -> Result<Uploader<'a>, UploadError> {
        let capabilities = lightcraft_bucket::Provider::parse(&r.provider).map(|p| p.capabilities());
        let conditional_put = capabilities.is_some_and(|c| c.conditional_put);
        let checksum_sha256 = capabilities.is_some_and(|c| c.checksum_sha256_put);
        // (a temporary manifest goes where a crash's leftovers are cleaned: never the folder's root)
        let work_dir = self.inner.store.pending_dir().and_then(|d| d.work_dir().ok());
        let opts = Options {
            prefix: r.prefix.clone(),
            conditional_put,
            parallel: 1,
            work_dir,
            read_back_limit: lightcraft_bucket_upload::READ_BACK_LIMIT,
            checksum_sha256,
        };
        Ok(Uploader::new(w, Some(rd), opts)?.with_counters(self.inner.store.counters().clone()))
    }

    fn upload_one(&self, job: &str, item: &Item, cancel: &AtomicBool) -> Result<Done, NotDone> {
        let path = &item.record.path();
        let store = &self.inner.store;
        let dir = store.pending_dir().ok_or_else(|| NotDone::Waiting("no folder of pending uploads on this computer".into()))?;
        let held = dir.lock(&item.id).map_err(NotDone::Failed)?.ok_or(NotDone::Elsewhere)?;
        // (read again under the lock: another process may have finished it)
        let item = dir.item(&item.id).ok_or(NotDone::Gone)?;
        if !dir.uploadable(&item) {
            return Err(NotDone::Staging);
        }
        if !item.file.is_file() {
            return Err(NotDone::Failed("its record is here but the original's file is gone".into()));
        }
        let rec = &item.record;
        let l = Location::new(&rec.reference, &rec.key);
        let r = reference_of(store, &rec.reference, rec.destination.as_ref(), rec.read_profile.as_deref(), rec.write_profile.as_deref(), "")
            .map_err(NotDone::Waiting)?;
        let w = store.writer(&r).map_err(NotDone::Waiting)?;
        let rd = store.client_for(&r).map_err(NotDone::Waiting)?;
        // the writer and the reader that verifies must both be the bucket recorded at import
        check_destination(rec.destination.clone(), w.destination().map_err(|e| sanitize(&e.to_string())), &r).map_err(NotDone::Waiting)?;
        check_destination(rec.destination.clone(), rd.destination().map_err(|e| sanitize(&e.to_string())), &r).map_err(NotDone::Waiting)?;
        // The SHA-256 taken while the original was copied into this folder is the one used: the file isn't read
        // a second time to hash it. The one read that sends it hashes it as it goes (`Client::put_file_with`), and
        // a copy damaged since is never sent whole, for any provider, whatever the bucket itself checks: the upload
        // fails as damaged and nothing is stored. Only a record without a hash has its file hashed here first.
        let hashed: Hashed = if lightcraft_bucket::is_sha256_hex(&rec.sha256) {
            Hashed { size: rec.size, sha256: rec.sha256.clone() }
        } else {
            hash_file(&item.file, cancel).map_err(not_done)?
        };
        // the file must still be the content its key was made from
        let stem = l.file_name().split('.').next().unwrap_or_default();
        if stem != hashed.sha256 || (!rec.sha256.is_empty() && rec.sha256 != hashed.sha256) {
            return Err(NotDone::Failed(format!("the original waiting for {} isn't the content its key was made from", store.display(path))));
        }
        let (w, rd) = (Store(w), Store(rd));
        let up = self.uploader(&r, &w, &rd).map_err(not_done)?;
        let src = Source {
            path: item.file.clone(),
            name: if rec.name.is_empty() { l.file_name().to_string() } else { rec.name.clone() },
            captured: rec.captured.clone(),
        };
        let progress = |done: u64, total: u64| {
            let mut st = lock(&self.inner.state);
            if let Some(j) = st.jobs.get_mut(job) {
                j.state = JobState::Uploading { done, total };
            }
            st.show_progress();
        };
        let done = up.upload(&src, &hashed, &rec.key, &progress, cancel).map_err(not_done)?;
        if !done.verified {
            // (kept: the object couldn't be shown to be this file, so this copy may be the only one)
            // (only its size matched: over the read-back limit, with no MD5 ETag and no content-sha256 metadata)
            return Err(NotDone::Failed(format!(
                "unverified: the object in the bucket ({}) couldn't be shown to be this file, only its size matched; the original is kept",
                if done.outcome == Outcome::Skipped { "there before this upload" } else { "just uploaded" }
            )));
        }
        if let Some(batch) = &rec.batch {
            let earlier = dir.batch_done(batch, &item.id).is_some_and(|d| d.uploaded);
            let record = DoneRecord {
                key: done.key.clone(),
                name: done.name.clone(),
                size: done.size,
                sha256: done.sha256.clone(),
                captured: done.captured.clone(),
                uploaded: earlier || done.outcome == Outcome::Uploaded,
            };
            if let Err(e) = dir.record_done(batch, &item.id, &record) {
                log::warn!("bucket uploads: import {batch}: {e}");
            }
        }
        // the object was shown to hold the file this computer hashed: its SHA-256 is known without ever reading it
        // back (by the provider's own checksum where it keeps one; else by the metadata this upload sent, or, for an
        // object found there, by its name)
        let source = match (done.check, done.outcome) {
            (lightcraft_bucket_upload::Check::Sha256Provider, _) => Sha256Source::Provider,
            (_, Outcome::Uploaded) => Sha256Source::Metadata,
            (_, Outcome::Skipped) => Sha256Source::Name,
        };
        let sha256 = super::Sha256Info { value: done.sha256.clone(), source, verified: true };
        // An object that was at the key already was judged without this copy being read (an upload's own read hashes
        // the copy, and so does the one that compares an MD5). Before it becomes the cached original it is hashed
        // once: a copy that went bad while it waited is dropped, never handed to the cache. The bucket's is the good
        // one, and is downloaded when it is next needed.
        let intact = if done.outcome == Outcome::Skipped && !done.md5_checked {
            match hash_file(&item.file, cancel) {
                Ok(h) => h.sha256 == done.sha256,
                Err(UploadError::Cancelled) => return Err(NotDone::Cancelled),
                Err(_) => false,
            }
        } else {
            true
        };
        if !intact {
            log::warn!(
                "bucket uploads: the copy of {} on this computer was damaged while it waited; its original is in the bucket already and \
                 verified, so the damaged copy is removed and not kept as a download",
                store.display(path)
            );
        }
        store.finish_pending(&item, held, done.size, done.etag.as_deref().unwrap_or_default(), Some(sha256), intact).map_err(NotDone::Failed)?;
        Ok(done)
    }
}

/// Whether an upload may go where a profile resolved on this computer sends it: only to the bucket recorded when it
/// was imported. No recorded bucket: it doesn't go at all.
fn check_destination(recorded: Option<Destination>, actual: Result<Destination, String>, r: &BucketRef) -> Result<(), String> {
    let recorded = recorded.ok_or_else(|| {
        format!(
            "the bucket this photo was imported for isn't recorded; import it again, or retry with the reference confirmed \
             (bucket.uploads {{\"retry\": true, \"confirm\": \"{}\"}})",
            r.id
        )
    })?;
    let actual = actual?;
    if actual != recorded {
        return Err(format!(
            "it was imported for {recorded}, but the credentials profile of reference '{}' on this computer is {actual} (fix the \
             credentials profile)",
            r.id
        ));
    }
    Ok(())
}

fn not_done(e: UploadError) -> NotDone {
    match e {
        UploadError::Cancelled => NotDone::Cancelled,
        e => NotDone::Failed(sanitize(&e.to_string())),
    }
}

impl UploadQueue for Uploads {
    fn progress(&self, path: &str) -> Option<(u64, u64)> {
        match lock(&self.inner.state).jobs.values().find(|j| j.path == path).map(|j| &j.state) {
            Some(JobState::Uploading { done, total }) => Some((*done, *total)),
            _ => None,
        }
    }

    fn resume(&self, _pending: Vec<String>) {
        self.reload(true);
    }
}

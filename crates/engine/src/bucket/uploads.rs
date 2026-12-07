//! The upload queue of `bucket.import`: originals pinned in the cache ([`BucketStore::pin_pending_upload`]) are put
//! in their bucket in the background by [`lightcraft_bucket_upload`], at most [`PARALLEL`] at once, with one
//! cancellable `bucketUpload` row (bytes) on the activity stack while any is going. A verified upload unpins its
//! original (it stays in the cache as an ordinary, evictable file). When every file of an import is in the bucket its
//! manifest is written.
//!
//! What the queue knows of each file (its original name, capture date, SHA-256, its import) is kept beside the cache's
//! index, in `uploads.json` of the cache folder (per machine, as the pins are), so uploads resume after a restart:
//! every pinned original is queued again when the library opens. One whose reference has no write profile usable on
//! this computer waits, with the reason, until it has one.
//!
//! Nothing here deletes an object, and undoing an import doesn't stop or undo its uploads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_bucket::{Error, ObjectMeta, PutOptions, PutResult};
use lightcraft_bucket_upload::{Done, Hashed, Options, Outcome, Reader, Source, UploadError, Uploader, Writer, hash_file};
use serde::{Deserialize, Serialize};

use super::store::sanitize;
use super::{BucketRef, BucketStore, Destination, Location, ObjectStore, UploadQueue};
use crate::activity::{Activity, Cancel, TaskGuard, Unit};

/// Files uploaded at once.
pub const PARALLEL: usize = 4;

/// The queue's file in the cache folder.
const FILE: &str = "uploads.json";

/// What the queue keeps of a file waiting for its upload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UploadInfo {
    /// The original file name.
    pub name: String,
    pub captured: Option<String>,
    pub size: u64,
    /// The SHA-256 its key was made from.
    pub sha256: String,
    /// The import it belongs to (its manifest).
    pub batch: Option<String>,
    /// The bucket it goes to, as people see it (`s3://bucket/`): the pins are per machine and the reference ids per
    /// library, so an upload waits rather than go to another library's bucket of the same reference id.
    pub bucket: String,
}

/// One import's files, for its manifest.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Batch {
    reference: String,
    paths: Vec<String>,
    /// The files in the bucket so far: key, name, size, sha256, captured, outcome.
    done: Vec<DoneEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DoneEntry {
    path: String,
    key: String,
    name: String,
    size: u64,
    sha256: String,
    captured: Option<String>,
    uploaded: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedFile {
    version: u32,
    jobs: BTreeMap<String, UploadInfo>,
    batches: BTreeMap<String, Batch>,
}

/// Where one upload is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum JobState {
    /// Waiting for a free worker.
    Queued,
    /// Being uploaded (bytes).
    Uploading { done: u64, total: u64 },
    /// Can't start on this computer now (no write profile, no reference): `reason`.
    Waiting { reason: String },
    /// Tried and failed: `error`. `bucket.uploads` with `retry` tries again.
    Failed { error: String },
    /// Stopped from its activity row: tried again with `retry` or when the library opens.
    Cancelled,
}

struct Job {
    info: UploadInfo,
    state: JobState,
}

/// What an import's files came to, once every one of them was tried.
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
    jobs: BTreeMap<String, Job>,
    batches: BTreeMap<String, Batch>,
    reports: Vec<BatchReport>,
    workers: usize,
    /// Manifests being written (a wait isn't over until they are).
    writing: usize,
    row: Option<Row>,
    /// The cache folder whose `uploads.json` was read.
    dir: Option<PathBuf>,
}

impl State {
    fn save(&self) {
        let Some(dir) = &self.dir else { return };
        let file =
            SavedFile { version: 1, jobs: self.jobs.iter().map(|(p, j)| (p.clone(), j.info.clone())).collect(), batches: self.batches.clone() };
        let Ok(text) = serde_json::to_vec_pretty(&file) else { return };
        let tmp = dir.join(format!("{FILE}.tmp"));
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, dir.join(FILE))) {
            log::warn!("bucket uploads: can't save {}: {e}", dir.join(FILE).display());
        }
    }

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
}

/// Why an upload didn't happen.
enum NotDone {
    Waiting(String),
    Failed(String),
    Cancelled,
}

impl Uploads {
    pub fn new(store: Arc<BucketStore>, activity: Activity) -> Uploads {
        Uploads { inner: Arc::new(Inner { store, activity, state: Mutex::new(State::default()), changed: Condvar::new() }) }
    }

    /// Read `uploads.json` of the cache folder in use (once per folder), queue every original pinned as waiting for its
    /// upload, and start: after a library opened or its references changed. Failed, cancelled and waiting uploads are
    /// tried again.
    pub fn reload(&self) {
        let dir = self.inner.store.cache_dir();
        let pending = self.inner.store.pending_uploads();
        {
            let mut st = lock(&self.inner.state);
            let had = !st.jobs.is_empty();
            if st.dir != dir {
                let saved: SavedFile =
                    dir.as_ref().and_then(|d| std::fs::read(d.join(FILE)).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
                st.jobs.retain(|_, j| matches!(j.state, JobState::Uploading { .. }));
                for (path, info) in saved.jobs {
                    st.jobs.entry(path).or_insert(Job { info, state: JobState::Queued });
                }
                st.batches = saved.batches;
                st.dir = dir;
            }
            // only pinned originals wait for an upload (an entry the cache no longer has is gone)
            st.jobs.retain(|p, j| pending.contains(p) || matches!(j.state, JobState::Uploading { .. }));
            for path in &pending {
                let job = st.jobs.entry(path.clone()).or_insert_with(|| Job { info: info_from_key(path), state: JobState::Queued });
                if !matches!(job.state, JobState::Uploading { .. }) {
                    job.state = JobState::Queued;
                }
            }
            // (no file is made in a cache folder that never had an upload)
            if had || !st.jobs.is_empty() {
                st.save();
            }
        }
        self.start();
    }

    /// Queue the uploads of one import (`files`: catalog path → what is known of it), as batch `batch` (its manifest
    /// is written once all of them are in the bucket).
    pub fn enqueue(&self, batch: &str, reference: &str, files: Vec<(String, UploadInfo)>) {
        {
            let mut st = lock(&self.inner.state);
            let mut b = Batch { reference: reference.to_string(), ..Batch::default() };
            for (path, mut info) in files {
                info.batch = Some(batch.to_string());
                b.paths.push(path.clone());
                if let Some(row) = st.row.as_mut() {
                    row.total = row.total.saturating_add(info.size);
                }
                st.jobs.insert(path, Job { info, state: JobState::Queued });
            }
            if !b.paths.is_empty() {
                st.batches.insert(batch.to_string(), b);
            }
            st.save();
        }
        self.start();
    }

    /// Queue again the uploads that failed, were cancelled or waited (all, or those of `paths`).
    pub fn retry(&self, paths: Option<&[String]>) -> usize {
        let n = {
            let mut st = lock(&self.inner.state);
            let mut n = 0;
            for (p, j) in st.jobs.iter_mut() {
                if paths.is_some_and(|ps| !ps.contains(p)) {
                    continue;
                }
                if matches!(j.state, JobState::Failed { .. } | JobState::Cancelled | JobState::Waiting { .. }) {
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
    pub fn list(&self) -> Vec<(String, UploadInfo, JobState)> {
        lock(&self.inner.state).jobs.iter().map(|(p, j)| (p.clone(), j.info.clone(), j.state.clone())).collect()
    }

    /// What the imports whose files were all tried came to (this session), oldest first.
    pub fn reports(&self) -> Vec<BatchReport> {
        lock(&self.inner.state).reports.clone()
    }

    /// The state of `path`'s upload, `None` when there is none (done, or never queued).
    pub fn state_of(&self, path: &str) -> Option<JobState> {
        lock(&self.inner.state).jobs.get(path).map(|j| j.state.clone())
    }

    /// Wait until no upload is queued or running (of `paths` only, when given), at most `limit`. Whether they all
    /// finished in time.
    pub fn wait(&self, paths: Option<&[String]>, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        let mut st = lock(&self.inner.state);
        loop {
            let busy = st
                .jobs
                .iter()
                .any(|(p, j)| paths.is_none_or(|ps| ps.contains(p)) && matches!(j.state, JobState::Queued | JobState::Uploading { .. }));
            if !busy && st.writing == 0 {
                return true;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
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
                let total = st.jobs.values().filter(|j| j.state == JobState::Queued).map(|j| j.info.size).sum();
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
                let found = st.jobs.iter_mut().find(|(_, j)| j.state == JobState::Queued).map(|(p, j)| {
                    j.state = JobState::Uploading { done: 0, total: j.info.size };
                    (p.clone(), j.info.clone())
                });
                match (found, cancel) {
                    (Some((path, info)), Some(cancel)) => {
                        if let Some(row) = &st.row {
                            row.guard.detail(&info.name);
                        }
                        Some((path, info, cancel))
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
            let Some((path, info, cancel)) = next else { return };
            let r = self.upload_one(&path, &info, &cancel);
            self.finish(&path, &info, r);
        }
    }

    fn finish(&self, path: &str, info: &UploadInfo, r: Result<Done, NotDone>) {
        let mut manifest = None;
        {
            let mut guard = lock(&self.inner.state);
            let st = &mut *guard;
            if let Some(row) = st.row.as_mut() {
                row.finished = row.finished.saturating_add(info.size);
            }
            match r {
                Ok(done) => {
                    self.inner.store.upload_verified(path, done.size, done.etag.as_deref().unwrap_or_default());
                    st.jobs.remove(path);
                    if let Some(id) = &info.batch
                        && let Some(b) = st.batches.get_mut(id)
                    {
                        b.done.push(DoneEntry {
                            path: path.to_string(),
                            key: done.key.clone(),
                            name: done.name.clone(),
                            size: done.size,
                            sha256: done.sha256.clone(),
                            captured: done.captured.clone(),
                            uploaded: done.outcome == Outcome::Uploaded,
                        });
                        let complete = b.paths.iter().all(|p| b.done.iter().any(|d| d.path == *p) || !st.jobs.contains_key(p));
                        if complete {
                            manifest = st.batches.remove(id).map(|b| (id.clone(), b));
                            st.writing += usize::from(manifest.is_some());
                        }
                    }
                }
                Err(NotDone::Waiting(reason)) => set(st, path, JobState::Waiting { reason }),
                Err(NotDone::Failed(error)) => {
                    log::warn!("bucket upload of {}: {error}", self.inner.store.display(path));
                    set(st, path, JobState::Failed { error });
                }
                Err(NotDone::Cancelled) => set(st, path, JobState::Cancelled),
            }
            st.save();
            st.show_progress();
            self.inner.changed.notify_all();
        }
        if let Some((id, batch)) = manifest {
            let report = self.write_manifest(&id, &batch);
            let mut st = lock(&self.inner.state);
            st.reports.push(report);
            st.writing = st.writing.saturating_sub(1);
            st.save();
            self.inner.changed.notify_all();
        }
    }

    /// The manifest of a finished import (when it sent something).
    fn write_manifest(&self, id: &str, batch: &Batch) -> BatchReport {
        let uploaded = batch.done.iter().filter(|d| d.uploaded).count();
        let mut report = BatchReport { batch: id.to_string(), uploaded, skipped: batch.done.len() - uploaded, manifest: None, manifest_error: None };
        if uploaded == 0 {
            return report;
        }
        let files: Vec<Done> = batch
            .done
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
            })
            .collect();
        let made = self.clients(&batch.reference).and_then(|(r, w, rd)| {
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

    /// The reference, its write client and its read client.
    fn clients(&self, id: &str) -> Result<(BucketRef, Arc<dyn ObjectStore>, Arc<dyn ObjectStore>), String> {
        let store = &self.inner.store;
        let r =
            store.reference(id).ok_or_else(|| format!("the library has no bucket reference '{id}' (open the library these uploads belong to)"))?;
        let w = store.writer(&r)?;
        let rd = store.reader(id)?;
        Ok((r, w, rd))
    }

    fn uploader<'a>(&self, r: &BucketRef, w: &'a Store, rd: &'a Store) -> Result<Uploader<'a>, UploadError> {
        let conditional_put = lightcraft_bucket::Provider::parse(&r.provider).is_some_and(|p| p.capabilities().conditional_put);
        let opts = Options { prefix: r.prefix.clone(), conditional_put, parallel: 1, work_dir: self.inner.store.cache_dir() };
        Ok(Uploader::new(w, Some(rd), opts)?.with_counters(self.inner.store.counters().clone()))
    }

    fn upload_one(&self, path: &str, info: &UploadInfo, cancel: &AtomicBool) -> Result<Done, NotDone> {
        let l = Location::parse(path).ok_or_else(|| NotDone::Failed(format!("{path}: not a bucket location")))?;
        let (r, w, rd) = self.clients(&l.reference).map_err(NotDone::Waiting)?;
        check_destination(self.inner.store.upload_destination(path), w.destination().map_err(|e| sanitize(&e.to_string())), &r)
            .map_err(NotDone::Waiting)?;
        let (file, _lease) = self
            .inner
            .store
            .local_file(path)
            .ok_or_else(|| NotDone::Failed("the original waiting for its upload is no longer in the cache".into()))?;
        let hashed: Hashed = hash_file(&file, cancel).map_err(not_done)?;
        // the cache file must still be the content its key was made from
        let stem = l.file_name().split('.').next().unwrap_or_default();
        if stem != hashed.sha256 || (!info.sha256.is_empty() && info.sha256 != hashed.sha256) {
            return Err(NotDone::Failed(format!("the cached original isn't the content of {} any more", self.inner.store.display(path))));
        }
        let (w, rd) = (Store(w), Store(rd));
        let up = self.uploader(&r, &w, &rd).map_err(not_done)?;
        let src = Source {
            path: file.clone(),
            name: if info.name.is_empty() { l.file_name().to_string() } else { info.name.clone() },
            captured: info.captured.clone(),
        };
        let progress = |done: u64, total: u64| {
            let mut st = lock(&self.inner.state);
            if let Some(j) = st.jobs.get_mut(path) {
                j.state = JobState::Uploading { done, total };
            }
            st.show_progress();
        };
        up.upload(&src, &hashed, &l.key, &progress, cancel).map_err(not_done)
    }
}

/// Whether an upload may go where the write profile resolved on this computer sends it: only to the bucket recorded in
/// its pin when it was imported ([`BucketStore::pin_pending_upload_to`]). No recorded bucket: it doesn't go at all.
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
            "it was imported for {recorded}, but the write profile of reference '{}' on this computer is {actual} (open the library \
             it was imported into, or fix the credentials profile)",
            r.id
        ));
    }
    Ok(())
}

fn set(st: &mut State, path: &str, state: JobState) {
    if let Some(j) = st.jobs.get_mut(path) {
        j.state = state;
    }
}

fn not_done(e: UploadError) -> NotDone {
    match e {
        UploadError::Cancelled => NotDone::Cancelled,
        e => NotDone::Failed(sanitize(&e.to_string())),
    }
}

/// What can be told of a pinned original with no record in `uploads.json`: its name from its key.
fn info_from_key(path: &str) -> UploadInfo {
    let l = Location::parse(path);
    let name = l.as_ref().map(|l| l.file_name().to_string()).unwrap_or_default();
    let sha256 = name.split('.').next().unwrap_or_default().to_string();
    UploadInfo { name, sha256, ..UploadInfo::default() }
}

impl UploadQueue for Uploads {
    fn progress(&self, path: &str) -> Option<(u64, u64)> {
        match lock(&self.inner.state).jobs.get(path).map(|j| &j.state) {
            Some(JobState::Uploading { done, total }) => Some((*done, *total)),
            _ => None,
        }
    }

    fn resume(&self, _pending: Vec<String>) {
        // (the pinned originals are read again with the queue's own file in `reload`)
        self.reload();
    }
}

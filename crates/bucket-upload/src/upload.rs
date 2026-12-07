//! [`Uploader`]: one file ([`Uploader::upload`]), or a run of files with a manifest ([`Uploader::run`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_bucket::{Client, Counters, Error, LabelGuard, ObjectMeta, Provider, PutOptions, PutResult};
use sha2::Digest;

use crate::{Hashed, UploadError, hash_file, is_md5_etag, manifest_json, manifest_key, object_key, object_metadata};

/// The label of the uploads' requests in the client's [`Counters`].
pub const LABEL: &str = "upload";
/// The label of the lookups that check an object before and after its upload.
pub const VERIFY_LABEL: &str = "upload:verify";

/// What uploads: [`Client::put_file_with`] (a test or the engine may put something else in front of it).
pub trait Writer: Sync {
    fn put(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error>;
}

/// What looks objects up (`HEAD`): the reference's read client. A write-only key can't.
pub trait Reader: Sync {
    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error>;
}

impl Writer for Client {
    fn put(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error> {
        self.put_file_with(key, src, opts)
    }
}

impl Reader for Client {
    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error> {
        Client::head(self, key)
    }
}

/// How an [`Uploader`] works.
#[derive(Clone, Debug)]
pub struct Options {
    /// Put before every key: empty, or ending in `/` (the library's bucket reference's prefix).
    pub prefix: String,
    /// Send `If-None-Match: *` with each upload ([`lightcraft_bucket::Capabilities::conditional_put`]; never on B2).
    pub conditional_put: bool,
    /// Files uploaded at once by [`Uploader::run`] (at least 1).
    pub parallel: usize,
    /// Where the manifest is written before it is uploaded (default: the system's temporary folder).
    pub work_dir: Option<PathBuf>,
}

impl Options {
    /// The options for `provider`: its conditional writes, 4 at once.
    pub fn new(provider: Provider, prefix: &str) -> Options {
        Options { prefix: prefix.to_string(), conditional_put: provider.capabilities().conditional_put, parallel: 4, work_dir: None }
    }
}

/// One local file to upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    /// The original file name (metadata and manifest; its extension names the object).
    pub name: String,
    /// The capture date, when known (metadata and manifest), as the caller words it (ISO 8601).
    pub captured: Option<String>,
}

impl Source {
    /// `path`, named by its file name, with no capture date.
    pub fn new(path: impl Into<PathBuf>) -> Source {
        let path = path.into();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Source { path, name, captured: None }
    }
}

/// What happened to a file that is now in the bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Sent now.
    Uploaded,
    /// Already there (same name, so the same content, and the same size): nothing sent.
    Skipped,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Uploaded => "uploaded",
            Outcome::Skipped => "skipped",
        }
    }
}

/// A file that is in the bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    pub key: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub captured: Option<String>,
    pub outcome: Outcome,
    /// The object's ETag as the bucket last reported it.
    pub etag: Option<String>,
    /// The object was looked up with the read client and its size (and MD5 ETag, when it has one) matched. `false`
    /// only without a read client.
    pub verified: bool,
    /// Its ETag is an MD5 and was compared with the file's.
    pub md5_checked: bool,
}

/// Progress of one file of a run.
#[derive(Clone, Copy, Debug)]
pub struct Progress<'a> {
    /// The file's place in the run's list.
    pub index: usize,
    pub key: &'a str,
    /// Bytes sent of `total` (the file's size).
    pub done: u64,
    pub total: u64,
}

/// What [`Uploader::run`] did.
#[derive(Debug, Default)]
pub struct Report {
    /// One per source, in order.
    pub files: Vec<Result<Done, UploadError>>,
    /// The manifest's key, when one was written.
    pub manifest: Option<String>,
    pub manifest_error: Option<UploadError>,
    pub cancelled: bool,
}

impl Report {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.files.iter().filter(|f| matches!(f, Ok(d) if d.outcome == outcome)).count()
    }

    pub fn failed(&self) -> usize {
        self.files.iter().filter(|f| f.is_err()).count()
    }
}

/// Uploads files into one bucket. See the crate docs.
pub struct Uploader<'a> {
    writer: &'a dyn Writer,
    reader: Option<&'a dyn Reader>,
    opts: Options,
    counters: Option<Arc<Counters>>,
}

impl<'a> Uploader<'a> {
    /// An uploader writing with `writer` and checking with `reader` (the reference's read client). Without a reader
    /// nothing can tell whether an object is there before or after an upload except the service's conditional write:
    /// refused ([`UploadError::Config`]) when the options don't have it.
    pub fn new(writer: &'a dyn Writer, reader: Option<&'a dyn Reader>, opts: Options) -> Result<Uploader<'a>, UploadError> {
        if reader.is_none() && !opts.conditional_put {
            return Err(UploadError::Config(
                "without a read client and without conditional writes an upload could replace an object: give a read profile".into(),
            ));
        }
        if !opts.prefix.is_empty() && !opts.prefix.ends_with('/') {
            return Err(UploadError::Config("the prefix must be empty or end in `/`".into()));
        }
        Ok(Uploader { writer, reader, opts, counters: None })
    }

    /// Count the requests under [`LABEL`] and [`VERIFY_LABEL`] in `counters` (the clients' own).
    pub fn with_counters(mut self, counters: Arc<Counters>) -> Uploader<'a> {
        self.counters = Some(counters);
        self
    }

    pub fn options(&self) -> &Options {
        &self.opts
    }

    fn scope(&self, label: &str) -> Option<LabelGuard<'_>> {
        self.counters.as_deref().map(|c| c.scope(label))
    }

    /// The object name of a file with this SHA-256 and name.
    pub fn key_for(&self, sha256: &str, name: &str) -> String {
        object_key(&self.opts.prefix, sha256, name)
    }

    /// Hash `src` and upload it under its content's name ([`Uploader::upload`]).
    pub fn upload_file(&self, src: &Source, progress: &(dyn Fn(u64, u64) + Sync), cancel: &AtomicBool) -> Result<Done, UploadError> {
        let hashed = hash_file(&src.path, cancel)?;
        let key = self.key_for(&hashed.sha256, &src.name);
        self.upload(src, &hashed, &key, progress, cancel)
    }

    /// Put `src` (whose digests are `hashed`) at `key`, unless the object is there: looked up first, `skipped` when
    /// it has the same size (and MD5); an object of that name that differs is a [`UploadError::Conflict`], never
    /// replaced. After the upload the object is looked up again and must match.
    pub fn upload(
        &self,
        src: &Source,
        hashed: &Hashed,
        key: &str,
        progress: &(dyn Fn(u64, u64) + Sync),
        cancel: &AtomicBool,
    ) -> Result<Done, UploadError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(UploadError::Cancelled);
        }
        let done = |outcome, etag: Option<String>, verified, md5_checked| Done {
            key: key.to_string(),
            name: src.name.clone(),
            size: hashed.size,
            sha256: hashed.sha256.clone(),
            captured: src.captured.clone(),
            outcome,
            etag,
            verified,
            md5_checked,
        };
        if let Some(meta) = self.look_up(key)? {
            let md5_checked = same_object(key, &meta, hashed, conflict)?;
            return Ok(done(Outcome::Skipped, Some(meta.etag), true, md5_checked));
        }
        let metadata = object_metadata(&src.name, src.captured.as_deref(), &hashed.sha256);
        let ext = crate::extension_of(&src.name).unwrap_or_default();
        let opts = PutOptions {
            content_type: crate::content_type(&ext),
            metadata: &metadata,
            if_none_match: self.opts.conditional_put,
            progress: Some(progress),
            cancel: Some(cancel),
        };
        let put = {
            let _label = self.scope(LABEL);
            self.writer.put(key, &src.path, &opts)
        };
        let put = match put {
            Ok(p) => p,
            // stored by someone else since the lookup (or there all along, without a reader): the same name, so the
            // same content; checked when it can be
            Err(Error::PreconditionFailed { .. }) => {
                return match self.look_up(key)? {
                    Some(meta) => {
                        let md5_checked = same_object(key, &meta, hashed, conflict)?;
                        Ok(done(Outcome::Skipped, Some(meta.etag), true, md5_checked))
                    }
                    None if self.reader.is_none() => Ok(done(Outcome::Skipped, None, false, false)),
                    None => Err(UploadError::Verify { key: key.to_string(), what: "refused as existing, but not found".into() }),
                };
            }
            Err(e) => return Err(UploadError::bucket(key, e)),
        };
        let put_md5 = put.etag.as_deref().is_some_and(is_md5_etag);
        if put_md5 && put.etag.as_deref().is_some_and(|e| !e.eq_ignore_ascii_case(&hashed.md5)) {
            return Err(UploadError::Verify { key: key.to_string(), what: "the ETag of the upload isn't the file's MD5".into() });
        }
        if self.reader.is_none() {
            return Ok(done(Outcome::Uploaded, put.etag, false, put_md5));
        }
        let meta = self.look_up(key)?.ok_or_else(|| UploadError::Verify { key: key.to_string(), what: "not found after the upload".into() })?;
        let md5_checked = same_object(key, &meta, hashed, verify)?;
        Ok(done(Outcome::Uploaded, Some(meta.etag), true, md5_checked || put_md5))
    }

    /// `HEAD` through the read client (`None` without one).
    fn look_up(&self, key: &str) -> Result<Option<ObjectMeta>, UploadError> {
        let Some(reader) = self.reader else { return Ok(None) };
        let _label = self.scope(VERIFY_LABEL);
        reader.head(key).map_err(|e| UploadError::bucket(key, e))
    }

    /// Upload `sources`, `parallel` at once, then (when not cancelled and something was sent) the manifest. A file
    /// that fails doesn't stop the others; a raised `cancel` stops them all.
    pub fn run(&self, sources: &[Source], progress: &(dyn Fn(Progress) + Sync), cancel: &AtomicBool) -> Report {
        let slots: Vec<Mutex<Option<Result<Done, UploadError>>>> = sources.iter().map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let work = || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let (Some(src), Some(slot)) = (sources.get(i), slots.get(i)) else { break };
                let r = self.run_one(i, src, progress, cancel);
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(r);
            }
        };
        std::thread::scope(|sc| {
            for _ in 0..self.opts.parallel.clamp(1, sources.len().max(1)) {
                sc.spawn(work);
            }
        });
        let files: Vec<Result<Done, UploadError>> =
            slots.into_iter().map(|s| s.into_inner().unwrap_or_else(PoisonError::into_inner).unwrap_or(Err(UploadError::Cancelled))).collect();
        let mut report = Report { files, cancelled: cancel.load(Ordering::Relaxed), ..Report::default() };
        // a run that sent nothing changed nothing: no manifest (a re-run of the same files is a no-op)
        if !report.cancelled && report.count(Outcome::Uploaded) > 0 {
            let done: Vec<Done> = report.files.iter().filter_map(|f| f.as_ref().ok().cloned()).collect();
            match self.write_manifest(&done, cancel) {
                Ok(key) => report.manifest = Some(key),
                Err(e) => report.manifest_error = Some(e),
            }
        }
        report
    }

    fn run_one(&self, index: usize, src: &Source, progress: &(dyn Fn(Progress) + Sync), cancel: &AtomicBool) -> Result<Done, UploadError> {
        let hashed = hash_file(&src.path, cancel)?;
        let key = self.key_for(&hashed.sha256, &src.name);
        let report = |done: u64, total: u64| progress(Progress { index, key: &key, done, total });
        report(0, hashed.size);
        let r = self.upload(src, &hashed, &key, &report, cancel);
        if r.is_ok() {
            report(hashed.size, hashed.size);
        }
        r
    }

    /// Write the manifest of `files` (`<prefix>manifests/<UTC time>-<id>.json`) and check it arrived. Never over an
    /// existing object: with conditional writes the service refuses one; without, it is looked up first.
    pub fn write_manifest(&self, files: &[Done], cancel: &AtomicBool) -> Result<String, UploadError> {
        let created = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
        let id = short_id(created, files);
        let key = manifest_key(&self.opts.prefix, created, &id);
        let text = serde_json::to_vec_pretty(&manifest_json(&id, created, files)).map_err(|e| UploadError::Read(e.to_string()))?;
        let dir = self.opts.work_dir.clone().unwrap_or_else(std::env::temp_dir);
        let file = dir.join(format!("lightcraft-manifest-{}-{id}.json", std::process::id()));
        std::fs::write(&file, &text).map_err(|e| UploadError::Read(format!("{}: {e}", file.display())))?;
        let r = self.put_manifest(&key, &file, text.len() as u64, cancel);
        // (our own temporary file, never anything in the bucket)
        let _ = std::fs::remove_file(&file);
        r.map(|()| key)
    }

    fn put_manifest(&self, key: &str, file: &Path, size: u64, cancel: &AtomicBool) -> Result<(), UploadError> {
        if self.look_up(key)?.is_some() {
            return Err(UploadError::Conflict { key: key.to_string(), what: "another manifest of that name".into() });
        }
        let opts = PutOptions {
            content_type: "application/json",
            metadata: &[],
            if_none_match: self.opts.conditional_put,
            progress: None,
            cancel: Some(cancel),
        };
        {
            let _label = self.scope(LABEL);
            self.writer.put(key, file, &opts).map_err(|e| match e {
                Error::PreconditionFailed { .. } => UploadError::Conflict { key: key.to_string(), what: "another manifest of that name".into() },
                e => UploadError::bucket(key, e),
            })?;
        }
        match self.look_up(key)? {
            Some(meta) if meta.size != size => Err(UploadError::Verify { key: key.to_string(), what: format!("{} bytes, not {size}", meta.size) }),
            None if self.reader.is_some() => Err(UploadError::Verify { key: key.to_string(), what: "not found after the upload".into() }),
            _ => Ok(()),
        }
    }
}

/// Whether `meta` describes the file `hashed`: the same size, and the same MD5 when its ETag is one (`Ok(true)`
/// when that was compared). Otherwise the error `make` builds.
fn same_object(key: &str, meta: &ObjectMeta, hashed: &Hashed, make: fn(key: String, what: String) -> UploadError) -> Result<bool, UploadError> {
    if meta.size != hashed.size {
        return Err(make(key.to_string(), format!("{} bytes, not {}", meta.size, hashed.size)));
    }
    if is_md5_etag(&meta.etag) {
        if !meta.etag.eq_ignore_ascii_case(&hashed.md5) {
            return Err(make(key.to_string(), "an ETag that isn't the file's MD5".into()));
        }
        return Ok(true);
    }
    Ok(false)
}

fn conflict(key: String, what: String) -> UploadError {
    UploadError::Conflict { key, what }
}

fn verify(key: String, what: String) -> UploadError {
    UploadError::Verify { key, what }
}

/// Eight hex digits from the time, the process and the files: two runs don't share a manifest name.
fn short_id(created: chrono::DateTime<chrono::Utc>, files: &[Done]) -> String {
    let mut h = sha2::Sha256::new();
    h.update(created.timestamp_nanos_opt().unwrap_or_default().to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(format!("{:?}", std::thread::current().id()).as_bytes());
    for f in files {
        h.update(f.key.as_bytes());
    }
    crate::hash::hex(h.finalize().get(..4).unwrap_or_default())
}

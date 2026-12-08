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

/// What looks objects up (`HEAD`) and reads them back: the reference's read client. A write-only key can't.
pub trait Reader: Sync {
    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error>;
    /// Bytes `offset..offset+len` of `key`, only while its ETag is `etag` (to verify an upload by reading it back).
    /// A reader that can't returns an error, and such an object stays unverified.
    fn get_range(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        let _ = (key, etag, offset, len);
        Err(Error::Io("this reader can't read objects back".into()))
    }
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

    fn get_range(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        Client::get_range_if_match(self, key, etag, offset, len)
    }
}

/// The largest object [`Uploader::upload`] verifies by reading it back whole, when the bucket gives neither an MD5
/// ETag nor the `content-sha256` metadata it was sent with (512 MiB: far above a raw photo; a bigger one is left
/// unverified rather than read again).
pub const READ_BACK_LIMIT: u64 = 512 << 20;

/// The size of each ranged read of a read-back.
const READ_BACK_CHUNK: u64 = 8 << 20;

/// How an object in the bucket was shown to be the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    /// The service's own SHA-256 of the whole object (`x-amz-checksum-sha256`) is the file's: nothing read back.
    Sha256Provider,
    /// Its ETag is an MD5, and the file's.
    Md5,
    /// Its `content-sha256` metadata is the file's SHA-256 (only for an object this upload just sent: metadata on an
    /// object found there is whatever its writer put).
    Sha256Metadata,
    /// It was read back and hashed: the file's SHA-256.
    ReadBack,
    /// Only its size could be compared (no reader, or over [`READ_BACK_LIMIT`] with nothing else to go by): not
    /// verified.
    SizeOnly,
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
    /// The largest object verified by reading it back ([`READ_BACK_LIMIT`]; 0: never read back).
    pub read_back_limit: u64,
    /// Send the file's SHA-256 as `x-amz-checksum-sha256` with each original
    /// ([`lightcraft_bucket::Capabilities::checksum_sha256_put`]; never on B2 or an unknown provider).
    pub checksum_sha256: bool,
}

impl Options {
    /// The options for `provider`: its conditional writes, 4 at once.
    pub fn new(provider: Provider, prefix: &str) -> Options {
        Options {
            prefix: prefix.to_string(),
            conditional_put: provider.capabilities().conditional_put,
            parallel: 4,
            work_dir: None,
            read_back_limit: READ_BACK_LIMIT,
            checksum_sha256: provider.capabilities().checksum_sha256_put,
        }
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
    /// The object was shown to hold the file's content (`check` is not [`Check::SizeOnly`]). An unverified upload
    /// isn't an error, but the caller must not treat the object as the file's only copy.
    pub verified: bool,
    /// Its ETag is an MD5 and was compared with the file's.
    pub md5_checked: bool,
    /// How it was verified.
    pub check: Check,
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
    md5_reads: std::sync::atomic::AtomicUsize,
}

/// A local file's MD5, read only when something asks for it and then once ([`crate::md5_file`]).
struct LazyMd5<'a> {
    path: &'a Path,
    sha256: &'a str,
    cancel: &'a AtomicBool,
    reads: &'a std::sync::atomic::AtomicUsize,
    value: std::cell::OnceCell<String>,
}

impl LazyMd5<'_> {
    /// Whether `etag` is an MD5 and this file's (the file is read for it only when the ETag is an MD5 at all).
    fn is(&self, etag: &str) -> Result<bool, UploadError> {
        if !is_md5_etag(etag) {
            return Ok(false);
        }
        if self.value.get().is_none() {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let _ = self.value.set(crate::md5_file(self.path, self.sha256, self.cancel)?);
        }
        Ok(self.value.get().is_some_and(|m| etag.trim_matches('"').eq_ignore_ascii_case(m)))
    }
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
        Ok(Uploader { writer, reader, opts, counters: None, md5_reads: std::sync::atomic::AtomicUsize::new(0) })
    }

    /// Count the requests under [`LABEL`] and [`VERIFY_LABEL`] in `counters` (the clients' own).
    pub fn with_counters(mut self, counters: Arc<Counters>) -> Uploader<'a> {
        self.counters = Some(counters);
        self
    }

    /// How many times a local file was read again for its MD5: only where an object could be told by nothing better
    /// (see [`Uploader::upload`]).
    pub fn md5_reads(&self) -> usize {
        self.md5_reads.load(Ordering::Relaxed)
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
        let done = |outcome, etag: Option<String>, check: Check| Done {
            key: key.to_string(),
            name: src.name.clone(),
            size: hashed.size,
            sha256: hashed.sha256.clone(),
            captured: src.captured.clone(),
            outcome,
            etag,
            verified: check != Check::SizeOnly,
            md5_checked: check == Check::Md5,
            check,
        };
        let md5 = LazyMd5 { path: &src.path, sha256: &hashed.sha256, cancel, reads: &self.md5_reads, value: std::cell::OnceCell::new() };
        if let Some(meta) = self.look_up(key)? {
            let check = self.same_object(key, &meta, hashed, &md5, false, conflict)?;
            return Ok(done(Outcome::Skipped, Some(meta.etag), check));
        }
        let metadata = object_metadata(&src.name, src.captured.as_deref(), &hashed.sha256);
        let ext = crate::extension_of(&src.name).unwrap_or_default();
        let opts = PutOptions {
            content_type: crate::content_type(&ext),
            metadata: &metadata,
            if_none_match: self.opts.conditional_put,
            checksum_sha256: self.opts.checksum_sha256,
            // (hashed once, by the caller: the service refuses a body that isn't those bytes)
            payload_sha256: Some(&hashed.sha256),
            progress: Some(progress),
            cancel: Some(cancel),
        };
        // the file isn't read a second time for the upload: its size is looked at, and the one read that sends it
        // hashes it too, holding back its last bytes unless it is still the content hashed (`Error::Damaged`). So a
        // complete body is only ever sent of those bytes, whatever the service checks; a service that compares the
        // body with the SHA-256 the request is signed with (or the checksum sent) refuses a wrong one as well.
        let size_now = std::fs::metadata(&src.path).map_err(|e| UploadError::Read(format!("{}: {e}", src.path.display())))?.len();
        if size_now != hashed.size {
            return Err(UploadError::Damaged { key: key.to_string(), what: format!("{size_now} bytes, not {}", hashed.size) });
        }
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
                        let check = self.same_object(key, &meta, hashed, &md5, false, conflict)?;
                        Ok(done(Outcome::Skipped, Some(meta.etag), check))
                    }
                    None if self.reader.is_none() => Ok(done(Outcome::Skipped, None, Check::SizeOnly)),
                    None => Err(UploadError::Verify { key: key.to_string(), what: "refused as existing, but not found".into() }),
                };
            }
            Err(Error::Damaged(what)) => return Err(UploadError::Damaged { key: key.to_string(), what }),
            Err(Error::Http { status: 400, code: Some(code), .. }) if code == "BadDigest" || code == "XAmzContentSHA256Mismatch" => {
                return Err(UploadError::Damaged { key: key.to_string(), what: format!("the bucket answered {code}") });
            }
            Err(e) => return Err(UploadError::bucket(key, e)),
        };
        if self.reader.is_none() {
            // nothing can look the object up: the answer to the upload is all there is. A service that was sent the
            // SHA-256 checked the body against it and says so by repeating it; else the ETag, when it is the file's
            // MD5 (one of an MD5's shape that isn't is no mismatch by itself: an encrypted bucket's ETags look so)
            let check = if put.checksum_sha256.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&hashed.sha256)) {
                Check::Sha256Provider
            } else if md5.is(put.etag.as_deref().unwrap_or_default())? {
                Check::Md5
            } else {
                Check::SizeOnly
            };
            return Ok(done(Outcome::Uploaded, put.etag, check));
        }
        let meta = self.look_up(key)?.ok_or_else(|| UploadError::Verify { key: key.to_string(), what: "not found after the upload".into() })?;
        // (the object found is the one this upload sent only when its ETag is the one the upload was answered with:
        // another writer may have replaced it since, and then its metadata says nothing)
        let own = put.etag.as_deref().is_some_and(|e| e.trim_matches('"') == meta.etag.trim_matches('"'));
        let check = self.same_object(key, &meta, hashed, &md5, own, verify)?;
        Ok(done(Outcome::Uploaded, Some(meta.etag), check))
    }

    /// Whether the object `meta` describes holds the file `hashed` describes: its size, then the service's own
    /// SHA-256 of it when the lookup gave one (proof by itself, and a mismatch when it differs), then its ETag when that is
    /// the file's MD5 (the file is read for its MD5 only then, and once), else (only for the object this upload sent:
    /// `own`; before the ETag when the upload carried its SHA-256) its `content-sha256` metadata, else (up to
    /// [`Options::read_back_limit`]) its bytes read back and hashed. An ETag of MD5's shape that differs is read back
    /// too (an encrypted bucket's ETags aren't MD5s). A mismatch is an error made by `make`; [`Check::SizeOnly`] when
    /// nothing but the size could be compared.
    fn same_object(
        &self,
        key: &str,
        meta: &ObjectMeta,
        hashed: &Hashed,
        md5: &LazyMd5,
        own: bool,
        make: fn(key: String, what: String) -> UploadError,
    ) -> Result<Check, UploadError> {
        if meta.size != hashed.size {
            return Err(make(key.to_string(), format!("{} bytes, not {}", meta.size, hashed.size)));
        }
        // the service's own SHA-256 of the whole object settles it either way, whoever wrote the object
        if let Some(theirs) = &meta.checksum_sha256 {
            if !theirs.eq_ignore_ascii_case(&hashed.sha256) {
                return Err(make(key.to_string(), "the bucket's SHA-256 of it isn't the file's".into()));
            }
            return Ok(Check::Sha256Provider);
        }
        // the file's MD5 is read only where the ETag is what there is to go by: an object that was there already
        // (from before uploads carried a checksum), or a provider that is sent none. The object this upload just
        // sent with its SHA-256 is told by the metadata it was sent with first, which costs no read
        let metadata_first = own && self.opts.checksum_sha256;
        if !metadata_first && md5.is(&meta.etag)? {
            return Ok(Check::Md5);
        }
        if own && let Some((_, sha)) = meta.metadata.iter().find(|(n, _)| n.eq_ignore_ascii_case("content-sha256")) {
            if !sha.trim().eq_ignore_ascii_case(&hashed.sha256) {
                return Err(make(key.to_string(), "its content-sha256 isn't the file's".into()));
            }
            return Ok(Check::Sha256Metadata);
        }
        if metadata_first && md5.is(&meta.etag)? {
            return Ok(Check::Md5);
        }
        let Some(reader) = self.reader else { return Ok(Check::SizeOnly) };
        if meta.size > self.opts.read_back_limit {
            return Ok(Check::SizeOnly);
        }
        let _label = self.scope(VERIFY_LABEL);
        let mut h = sha2::Sha256::new();
        let mut at = 0u64;
        while at < meta.size {
            let len = READ_BACK_CHUNK.min(meta.size - at);
            let bytes = match reader.get_range(key, &meta.etag, at, len) {
                Ok(b) => b,
                // (can't be read back: unverified, never a mismatch)
                Err(Error::Io(_)) => return Ok(Check::SizeOnly),
                Err(e) => return Err(UploadError::bucket(key, e)),
            };
            if bytes.len() as u64 != len {
                return Err(make(key.to_string(), "it reads back shorter than its size".into()));
            }
            h.update(&bytes);
            at += len;
        }
        if crate::hash::hex(&h.finalize()) != hashed.sha256 {
            return Err(make(key.to_string(), "it reads back as other content".into()));
        }
        Ok(Check::ReadBack)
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
        // (`.partial`: a leftover of a crash is a temporary file to whoever cleans `dir`)
        let file = dir.join(format!("lightcraft-manifest-{}-{id}.json.partial", std::process::id()));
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
            checksum_sha256: false,
            payload_sha256: None,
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

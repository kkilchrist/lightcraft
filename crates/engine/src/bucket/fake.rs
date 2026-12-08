//! An in-memory bucket for tests: objects, a request log, and switches for "offline" and for a slow download that
//! waits until it is cancelled. Other crates' tests reach it through the `test-support` feature.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_bucket::{Error, ListPage, ObjectMeta, ObjectSummary, PutOptions, PutResult};

use super::{BucketRef, Connector, ObjectStore, ProfileConnector};

/// What a listing can be made to fail with ([`FakeBucket::list_error`]): the bucket client's own error.
pub use lightcraft_bucket::Error as ListError;

/// One request the fake answered (or refused).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    List(String),
    Head(String),
    Range { key: String, offset: u64, len: u64 },
    Whole(String),
    Put(String),
}

#[derive(Default)]
pub struct FakeBucket {
    objects: Mutex<BTreeMap<String, (Vec<u8>, String)>>,
    pub calls: Mutex<Vec<Call>>,
    pub offline: AtomicBool,
    /// Ranged reads fail as unreachable; every other request is answered.
    pub ranges_offline: AtomicBool,
    /// A whole-object download sends its first chunk and then waits for its cancel flag.
    pub hold_downloads: AtomicBool,
    /// An upload reports half its bytes and then waits until this is lowered or it is cancelled.
    pub hold_uploads: AtomicBool,
    /// Uploads fail with HTTP 500 (after being logged).
    pub fail_uploads: AtomicBool,
    /// Listings never end: every page is `1000` folders of its own and a continuation token, a new one each page, or
    /// the same one every time when this holds `Some(true)`.
    pub endless_listing: Mutex<Option<bool>>,
    /// Pages listed (with `endless_listing`).
    pub pages_listed: std::sync::atomic::AtomicUsize,
    /// The bucket this fake says it is ([`ObjectStore::destination`]); `None`: `s3` `photos-1` at the S3 default.
    pub identity: Mutex<Option<super::Destination>>,
    next_etag: Mutex<u64>,
    /// The `x-amz-meta-*` values each upload was sent with (lower-case names, no prefix), as HEAD returns them.
    metadata: Mutex<BTreeMap<String, Vec<(String, String)>>>,
    /// The counting label each whole download was made under ([`super::BucketStore::labelled`]).
    pub whole_labels: Mutex<Vec<String>>,
    /// The bucket keeps the SHA-256 an upload carries (`x-amz-checksum-sha256`) and gives it back with `HEAD` and
    /// `GET`, as a provider with additional checksums does.
    pub keeps_checksums: AtomicBool,
    /// The provider's own SHA-256 of each object that has one (lower-case hex).
    checksums: Mutex<BTreeMap<String, String>>,
    /// Each upload's key and whether it carried its SHA-256 for the provider to keep.
    pub put_checksums: Mutex<Vec<(String, bool)>>,
    /// Whole downloads that were asked to hash what they wrote.
    pub hashed_downloads: std::sync::atomic::AtomicUsize,
    /// Listings fail with this (after being logged): a key the service refuses, a bucket it doesn't have.
    pub list_error: Mutex<Option<Error>>,
    /// The buckets typed credentials were checked against ([`FakeBucket::profile_connector`]): provider, endpoint in
    /// use, region and bucket. Never a key.
    pub typed: Mutex<Vec<(String, String, String, String)>>,
    /// Sizes the bucket says some objects have, whatever bytes the fake holds ([`FakeBucket::claim_size`]).
    claimed_sizes: Mutex<BTreeMap<String, u64>>,
}

impl FakeBucket {
    pub fn new() -> Arc<FakeBucket> {
        Arc::new(FakeBucket::default())
    }

    /// Put (or replace, with a new ETag) `key`.
    pub fn put(&self, key: &str, bytes: Vec<u8>) {
        self.metadata.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
        self.checksums.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
        let mut n = self.next_etag.lock().unwrap_or_else(PoisonError::into_inner);
        *n += 1;
        self.objects.lock().unwrap_or_else(PoisonError::into_inner).insert(key.to_string(), (bytes, format!("etag-{n}")));
    }

    /// Say that the provider's own SHA-256 of `key` is `sha256` (hex), as `HEAD` and `GET` then report.
    /// From now on a listing and a `HEAD` say `key` is `size` bytes (a large original, without the fake holding
    /// that many bytes). For tests of what is asked before a download: one is not made of it.
    pub fn claim_size(&self, key: &str, size: u64) {
        self.claimed_sizes.lock().unwrap_or_else(PoisonError::into_inner).insert(key.to_string(), size);
    }

    fn size_said(&self, key: &str, bytes: usize) -> u64 {
        self.claimed_sizes.lock().unwrap_or_else(PoisonError::into_inner).get(key).copied().unwrap_or(bytes as u64)
    }

    /// The object is gone from the bucket.
    pub fn remove(&self, key: &str) {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
    }

    pub fn set_checksum(&self, key: &str, sha256: &str) {
        self.checksums.lock().unwrap_or_else(PoisonError::into_inner).insert(key.to_string(), sha256.to_string());
    }

    /// Set the user metadata `name` of `key` (as its writer would have).
    pub fn set_metadata(&self, key: &str, name: &str, value: &str) {
        let mut all = self.metadata.lock().unwrap_or_else(PoisonError::into_inner);
        let of = all.entry(key.to_string()).or_default();
        of.retain(|(n, _)| n != name);
        of.push((name.to_string(), value.to_string()));
    }

    /// The SHA-256 (hex) of the bytes at `key`.
    pub fn sha256_of(&self, key: &str) -> String {
        let objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        lightcraft_bucket::sigv4::sha256_hex(objects.get(key).map(|(b, _)| b.as_slice()).unwrap_or_default())
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    /// Whole-object downloads made.
    /// The size of the object at `key` (0 when there is none).
    pub fn meta_size(&self, key: &str) -> u64 {
        self.meta(key).map_or(0, |m| m.size)
    }

    pub fn whole_downloads(&self) -> usize {
        self.calls().iter().filter(|c| matches!(c, Call::Whole(_))).count()
    }

    pub fn default_identity() -> super::Destination {
        super::Destination { provider: "s3".into(), endpoint: "https://s3.us-east-1.amazonaws.com".into(), bucket: "photos-1".into() }
    }

    /// Uploads made (or tried).
    pub fn puts(&self) -> usize {
        self.calls().iter().filter(|c| matches!(c, Call::Put(_))).count()
    }

    /// Whether `key` is in the bucket.
    pub fn has(&self, key: &str) -> bool {
        self.meta(key).is_some()
    }

    /// The metadata `key` was uploaded with, by name.
    pub fn metadata_of(&self, key: &str) -> Option<BTreeMap<String, String>> {
        self.meta(key).map(|m| m.metadata.into_iter().collect())
    }

    /// The bytes ranged reads asked for.
    pub fn range_bytes(&self) -> u64 {
        self.calls().iter().map(|c| if let Call::Range { len, .. } = c { *len } else { 0 }).sum()
    }

    fn log(&self, c: Call) -> Result<(), Error> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).push(c);
        if self.offline.load(Ordering::Relaxed) { Err(Error::Offline("connect: network is unreachable".into())) } else { Ok(()) }
    }

    /// A connector handing out this bucket for every reference.
    pub fn connector(self: &Arc<Self>) -> Connector {
        let me = self.clone();
        Arc::new(move |_: &BucketRef, _| Ok(me.clone() as Arc<dyn ObjectStore>))
    }

    /// A connector handing out this bucket for credentials a person typed, noting where they point
    /// ([`FakeBucket::typed`]).
    pub fn profile_connector(self: &Arc<Self>) -> ProfileConnector {
        let me = self.clone();
        Arc::new(move |p: &lightcraft_bucket::Profile, _| {
            let endpoint = p.endpoint_url().map_err(|e| e.to_string())?;
            me.typed.lock().unwrap_or_else(PoisonError::into_inner).push((
                p.provider.name().to_string(),
                endpoint,
                p.region.clone(),
                p.bucket.clone(),
            ));
            Ok(me.clone() as Arc<dyn ObjectStore>)
        })
    }

    fn meta(&self, key: &str) -> Option<ObjectMeta> {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner).get(key).map(|(b, e)| ObjectMeta {
            size: self.size_said(key, b.len()),
            etag: e.clone(),
            last_modified: None,
            content_type: None,
            metadata: self.metadata.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned().unwrap_or_default(),
            checksum_sha256: self.checksums.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned(),
            body_sha256: None,
        })
    }
}

impl ObjectStore for FakeBucket {
    fn list(&self, prefix: &str, delimiter: Option<char>, _continuation: Option<&str>) -> Result<ListPage, Error> {
        self.log(Call::List(prefix.to_string()))?;
        if let Some(e) = self.list_error.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            return Err(e);
        }
        if let Some(repeat) = *self.endless_listing.lock().unwrap_or_else(PoisonError::into_inner) {
            let n = self.pages_listed.fetch_add(1, Ordering::Relaxed);
            let common_prefixes = (0..1000).map(|i| format!("{prefix}p{n}-{i}/")).collect();
            let next_token = Some(if repeat { "again".to_string() } else { format!("t{n}") });
            return Ok(ListPage { common_prefixes, next_token, ..ListPage::default() });
        }
        let mut page = ListPage::default();
        for (k, (b, e)) in self.objects.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            let Some(rest) = k.strip_prefix(prefix) else { continue };
            if let Some(d) = delimiter
                && let Some(at) = rest.find(d)
            {
                let p = format!("{prefix}{}", &rest[..=at]);
                if !page.common_prefixes.contains(&p) {
                    page.common_prefixes.push(p);
                }
                continue;
            }
            page.objects.push(ObjectSummary { key: k.clone(), size: self.size_said(k, b.len()), etag: e.clone(), last_modified: None });
        }
        Ok(page)
    }

    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error> {
        self.log(Call::Head(key.to_string()))?;
        Ok(self.meta(key))
    }

    fn get_range_if_match(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        self.log(Call::Range { key: key.to_string(), offset, len })?;
        if self.ranges_offline.load(Ordering::Relaxed) {
            return Err(Error::Offline("read: connection reset".into()));
        }
        let objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        let (b, e) = objects.get(key).ok_or_else(|| Error::NotFound { key: key.to_string() })?;
        if e != etag {
            return Err(Error::PreconditionFailed { code: Some("PreconditionFailed".into()) });
        }
        let end = (offset + len).min(b.len() as u64);
        Ok(b[offset as usize..end as usize].to_vec())
    }

    fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        let etag = self.meta(key).map(|m| m.etag).unwrap_or_default();
        self.get_range_if_match(key, &etag, offset, len)
    }

    fn get_to_file(
        &self,
        key: &str,
        dest: &Path,
        opts: &lightcraft_bucket::GetOptions<'_>,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &AtomicBool,
    ) -> Result<ObjectMeta, Error> {
        self.log(Call::Whole(key.to_string()))?;
        if let Some(m) = self.meta(key) {
            if opts.if_match.is_some_and(|e| e.trim_matches('"') != m.etag.trim_matches('"')) {
                return Err(Error::PreconditionFailed { code: Some("PreconditionFailed".into()) });
            }
            if opts.max_bytes.is_some_and(|max| m.size > max) {
                return Err(Error::Protocol(format!("the object is {} bytes, over the allowed", m.size)));
            }
        }
        self.whole_labels.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(super::store::current_label());
        let bytes = self
            .objects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .map(|(b, _)| b.clone())
            .ok_or_else(|| Error::NotFound { key: key.to_string() })?;
        let mut meta = self.meta(key).ok_or_else(|| Error::NotFound { key: key.to_string() })?;
        // (as the client: hashed as written when asked, unless the provider gave its own)
        if opts.sha256 && meta.checksum_sha256.is_none() {
            self.hashed_downloads.fetch_add(1, Ordering::Relaxed);
            meta.body_sha256 = Some(lightcraft_bucket::sigv4::sha256_hex(&bytes));
        }
        let part = dest.with_extension(format!("{}.partial", dest.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default()));
        let half = bytes.len() / 2;
        std::fs::write(&part, &bytes[..half]).map_err(|e| Error::Io(e.to_string()))?;
        progress(half as u64, Some(bytes.len() as u64));
        while self.hold_downloads.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&part);
            return Err(Error::Cancelled);
        }
        std::fs::write(&part, &bytes).map_err(|e| Error::Io(e.to_string()))?;
        progress(bytes.len() as u64, Some(bytes.len() as u64));
        std::fs::rename(&part, dest).map_err(|e| Error::Io(e.to_string()))?;
        Ok(meta)
    }

    fn destination(&self) -> Result<super::Destination, Error> {
        Ok(self.identity.lock().unwrap_or_else(PoisonError::into_inner).clone().unwrap_or_else(FakeBucket::default_identity))
    }

    fn put_file(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error> {
        self.log(Call::Put(key.to_string()))?;
        if self.fail_uploads.load(Ordering::Relaxed) {
            return Err(Error::Http { status: 500, code: Some("InternalError".into()), message: None });
        }
        let bytes = std::fs::read(src).map_err(|e| Error::Io(e.to_string()))?;
        // (as the client does: the file is hashed as it is read to be sent, and one that isn't the SHA-256 it was
        // sent with is never sent whole. No bucket is asked to notice, so this holds for one that checks nothing.)
        if opts.payload_sha256.is_some_and(|h| h != lightcraft_bucket::sigv4::sha256_hex(&bytes)) {
            return Err(Error::Damaged(format!("{} is no longer the content that was hashed", src.display())));
        }
        let len = bytes.len() as u64;
        let progress = |n| {
            if let Some(p) = opts.progress {
                p(n, len)
            }
        };
        let cancelled = || opts.cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        progress(len / 2);
        while self.hold_uploads.load(Ordering::Relaxed) && !cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if cancelled() {
            return Err(Error::Cancelled);
        }
        if opts.if_none_match && self.meta(key).is_some() {
            return Err(Error::PreconditionFailed { code: Some("PreconditionFailed".into()) });
        }
        let sha256 = lightcraft_bucket::sigv4::sha256_hex(&bytes);
        self.put(key, bytes);
        self.metadata.lock().unwrap_or_else(PoisonError::into_inner).insert(key.to_string(), opts.metadata.to_vec());
        self.put_checksums.lock().unwrap_or_else(PoisonError::into_inner).push((key.to_string(), opts.checksum_sha256));
        let kept = opts.checksum_sha256 && self.keeps_checksums.load(Ordering::Relaxed);
        if kept {
            self.set_checksum(key, &sha256);
        }
        progress(len);
        Ok(PutResult { etag: self.meta(key).map(|m| m.etag), checksum_sha256: kept.then_some(sha256) })
    }
}

//! The engine's side of the bucket: the references in use, what is known of their objects (sizes and ETags from
//! listings and `HEAD`), the local cache of originals, reachability, downloads, ranged reads and the ranged header
//! probe. One [`BucketStore`] per session, shared (`Arc`) with the file hooks, which run on render and import
//! threads.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use lightcraft_bucket::{Counters, Error, ListPage, Sha256Source};
use serde::Serialize;
use serde_json::Value;

use super::cache::{Cache, DEFAULT_LIMIT_MB, Destination, Pin};
use super::object_store::{
    Connector, FileStamp, NoKeys, ObjectStore, ProfileConnector, default_connector, default_profile_connector, file_stamp, missing_keys,
};
use super::pending::{Claim, Item, ItemLock, Kept, PendingDir, Record, Staged};
use super::spans::{Spans, joined, union};
use super::{BUCKET_CANCELLED, BUCKET_NO_KEYS, BUCKET_OFFLINE, BUCKET_REMOTE, BucketRef, Location};
use crate::activity::{Activity, Cancel, Unit};
use crate::media::{ProbeInfo, RangeFile};

/// How long a reference that was found unreachable is not asked again: loads fail at once with [`BUCKET_OFFLINE`]
/// meanwhile, so a grid of remote photos doesn't wait out one timeout per cell. The next request after it goes out.
pub const OFFLINE_BACKOFF: Duration = Duration::from_secs(15);

/// Ranges to fetch of an object that lie at most this far apart are fetched in one request, the bytes between them
/// included. Those bytes are paid for and thrown away, so the gap is small: on a 10 Mbit/s link 32 KiB take about as
/// long as the quickest request does to be answered (some 30 ms), so joining never makes a read slower, and where
/// downloaded bytes are billed it costs a few times the request it saves, at most (measured on S3: the ranges a Sony
/// raw's readers name in one round are either under 1 KiB apart or over 80 KiB).
pub const RANGE_MERGE_GAP: u64 = 32 * 1024;

/// A read nobody announced ([`RangeFile::prefetch`]) asks for at least this much from where what it lacks begins (up
/// to bytes already held, or the object's end), so the small reads of a parser that walks a header in order become a
/// few requests instead of one each. It is the prefix the header readers start with (`files::PLAN_PREFIX`): the 4 KiB
/// a preview reads first and the 64 KiB it reads next are one request. A read of this much or more, and every
/// announced range, is fetched as it is.
pub const READ_AHEAD: u64 = 64 * 1024;

/// Ranged requests to one bucket at once, at most: the connections the client keeps open to a host
/// (`lightcraft_bucket::ClientConfig::max_idle_per_host`), so none of them waits for a new connection to be set up.
const RANGE_REQUESTS_AT_ONCE: usize = 8;

/// Requests one open object makes at once for the ranges of a round ([`RangeFile::prefetch`]), at most: all the turns
/// there are, which the objects read at once share.
const ROUND_THREADS: usize = RANGE_REQUESTS_AT_ONCE;

/// A ranged read in the background may fetch at most this share (in percent) of an object: past it the read fails
/// with [`BUCKET_REMOTE`]. A reader that falls back to the whole file (an embedded preview the header can't locate)
/// would otherwise download the original range by range.
const BACKGROUND_SHARE_PCT: u64 = 75;

/// Why a key no request may name is refused ([`lightcraft_bucket::valid_key`]).
const UNSAFE_KEY: &str = "the object key has a `.` or `..` segment or a control character: no request can name it";

/// Objects [`BucketStore::probe_ahead`] describes at once.
const PROBES_AHEAD: usize = 8;

/// The most pages [`BucketStore::list_all`] follows (a page holds up to 1000 entries).
pub const MAX_LIST_PAGES: usize = 200;

/// The largest single original downloaded whole without the person agreeing first, by default
/// (`bucket.cache {maxUnpromptedDownloadPerFileMb}` sets it per machine, in MB; 0: always ask). It holds for every
/// whole download: one photo opened at full size, one photo fetched, each file of a larger action, and a grid cell's
/// thumbnail (which is never asked about: a larger original is not downloaded for it). Ranged reads never count.
pub const MAX_UNPROMPTED_DOWNLOAD_PER_FILE: u64 = 250 << 20;

/// The most bytes of whole originals one action of several files may start downloading without the person agreeing
/// first, by default (`bucket.cache {maxUnpromptedDownloadPerFolderMb}` sets it per machine, in MB; 0: always ask).
/// "Per folder" is the name it was given, for adding a folder; it holds for any action on several files: `bucket.add`
/// of a prefix or a list of keys, and `bucket.fetch`, an export, a Smart Preview build or any other command over
/// several photos. Ranged reads never count.
pub const MAX_UNPROMPTED_DOWNLOAD_PER_FOLDER: u64 = 1024 << 20;

/// Whole downloads for grid thumbnails at once, at most: a grid scrolled through a folder doesn't fill the link.
pub const THUMBNAIL_DOWNLOADS: usize = 2;

/// How long a grid thumbnail waits for one of the [`THUMBNAIL_DOWNLOADS`] turns before it gives up (not downloaded):
/// a render worker never waits long behind other thumbnails' downloads.
pub const THUMBNAIL_TURN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Why a SHA-256 the object's writer gave (by `source`) isn't used: a download of the whole object hashed otherwise.
fn refuted_text(source: Sha256Source) -> String {
    format!("the SHA-256 its {} gives isn't its content (hashed as it was downloaded): not used", source.name())
}

/// Read the object index's file, if it hasn't been ([`super::objects::ObjectIndex::open`] reads nothing). Off the
/// window's thread; the index isn't held while the file is read.
fn load_index(index: &Mutex<super::objects::ObjectIndex>) {
    let Some(dir) = lock(index).to_load() else { return };
    let disk = super::objects::read_file(&dir);
    lock(index).loaded(&dir, disk);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An object's SHA-256: as its bucket holds it (nobody on this computer hashed the object to get it), or, for an
/// object the bucket says nothing of, as this computer found it while downloading the object whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sha256Info {
    /// Lower-case hex.
    pub value: String,
    /// Who says so: the provider (its own checksum of the whole object), this computer (`download`: hashed as the
    /// whole object came), or the object's writer (its `content-sha256` metadata, or its name in the uploader's
    /// layout).
    pub source: Sha256Source,
    /// Known to be the content: always for the provider's; for a writer's word, once a download of the whole object
    /// was hashed as it came and agreed (or this computer uploaded the object and verified it).
    pub verified: bool,
}

impl Sha256Info {
    /// `{value, source, verified}`, as `bucket.status` and `bucket.add` give it.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"value": self.value, "source": self.source.name(), "verified": self.verified})
    }
}

/// What is known of an object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectInfo {
    pub size: u64,
    /// Without quotes; empty when the service gave none.
    pub etag: String,
    pub last_modified: Option<chrono::DateTime<chrono::Utc>>,
    /// Its SHA-256 as the bucket holds it, for this version (ETag) of the object.
    pub sha256: Option<Sha256Info>,
    /// Why there is none although the bucket says one (two sources differ, or a download showed it false).
    pub sha256_warning: Option<String>,
    /// A SHA-256 its metadata or name gave that a download showed not to be its content.
    pub sha256_refuted: Option<String>,
}

/// Where a photo's original is, for the badges and `bucket.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum BucketState {
    /// In the local cache.
    Local,
    /// In the bucket only.
    Remote,
    /// Being downloaded into the cache: bytes done of total (0: not known yet).
    Downloading { done: u64, total: u64 },
    /// In the cache only, waiting for the uploader (pinned).
    PendingUpload,
    /// Being uploaded by the uploader.
    Uploading { done: u64, total: u64 },
    /// Not in the cache, and the last request to its bucket found it unreachable.
    Unreachable,
    /// Not in the cache, and this computer has no keys for its bucket ([`BucketStore::without_keys`]): nothing is
    /// asked of the bucket until they are added.
    NoKeys,
    /// Not in the cache, and the folder of originals waiting to upload can't be read now: it may wait there (this
    /// computer's only copy), so it is never said to be in the bucket.
    Unknown,
}

/// How the ranged header probe (or the whole-file probe) described a file at import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRoute {
    /// `header` (a HEIF's boxes), `planned` (a raw's headers, ranges named by `lightcraft_raw::sparse::header_plan`) or
    /// `whole` (the original downloaded into the cache, or read from it).
    pub route: &'static str,
    /// Bytes fetched from the bucket for it (0 for a whole-file probe of an original already cached).
    pub bytes: u64,
    /// The object's size.
    pub size: u64,
}

/// Totals of the ranged reads under one label (`thumbnail:arw`, `preview:raf`, `probe:hif`…).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RangedTally {
    /// Objects opened for ranged reads.
    pub opens: u64,
    /// Range requests made.
    pub requests: u64,
    /// Bytes they fetched.
    pub bytes_fetched: u64,
    /// The sizes of the objects opened, added up (what reading them whole would have cost).
    pub object_bytes: u64,
}

/// The cache as `bucket.cache` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheReport {
    /// The cache folder (`None`: no cache folder is known on this machine).
    pub dir: Option<String>,
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub files: usize,
    /// Of them, pinned (waiting for their upload: never evicted).
    pub pinned: usize,
    /// Why the folder isn't in use as the cache (one with other files in it, a link), when it isn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Something to know about the folder (an index that didn't read and was set aside).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// The folder of originals waiting for their upload on this computer (`None`: none is in use).
    pub pending_dir: Option<String>,
    /// Originals waiting there, and their bytes.
    pub pending_files: usize,
    pub pending_bytes: u64,
    /// Records there whose original file is gone, and files there with no record (both kept, never removed).
    pub pending_missing: usize,
    pub pending_orphans: usize,
    /// Why that folder isn't in use, when it isn't (then nothing can be imported with upload).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_error: Option<String>,
    /// Why that folder can't be read now (the counts above are from the last time it could): what waits is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_unreadable: Option<String>,
}

/// The folder of originals waiting for upload, as the store knows it.
#[derive(Default)]
struct PendingState {
    dir: Option<PendingDir>,
    error: Option<String>,
    /// By catalog path.
    items: HashMap<String, Item>,
    missing: Vec<Item>,
    orphans: usize,
    /// Why the folder couldn't be read the last time (what was read before is kept meanwhile).
    unreadable: Option<String>,
}

/// The uploader's queue (not part of this module): registered with [`BucketStore::register_upload_queue`], it tells
/// the store which photos it is uploading, and is handed the pinned originals the cache found waiting
/// ([`BucketStore::pending_uploads`]) when it registers, so uploads resume after a restart.
pub trait UploadQueue: Send + Sync {
    /// Upload progress of the photo at `path` (`bucket://…`), while it is being uploaded: bytes done and total.
    fn progress(&self, path: &str) -> Option<(u64, u64)>;
    /// The originals waiting for their upload (pinned [`Pin::PendingUpload`] in the cache), by catalog path.
    fn resume(&self, pending: Vec<String>);
}

/// One bucket reference in use.
struct Remote {
    reference: BucketRef,
    client: Mutex<Option<Arc<dyn ObjectStore>>>,
    objects: RwLock<HashMap<String, ObjectInfo>>,
    /// The keys whose entry in `objects` is from this computer's object index and that the bucket hasn't said or
    /// confirmed in this session: the object may have changed since.
    unconfirmed: RwLock<std::collections::HashSet<String>>,
    /// Until when requests are not made (see [`OFFLINE_BACKOFF`]).
    down_until: Mutex<Option<Instant>>,
    /// The last request found the bucket unreachable (cleared by the next one that reaches it).
    unreachable: AtomicBool,
    /// Ranged requests running now, and their turn ([`RANGE_REQUESTS_AT_ONCE`]).
    range_slots: (Mutex<usize>, std::sync::Condvar),
}

/// One of a bucket's [`RANGE_REQUESTS_AT_ONCE`] turns, until dropped.
struct RangeSlot<'a>(&'a Remote);

impl Drop for RangeSlot<'_> {
    fn drop(&mut self) {
        *lock(&self.0.range_slots.0) -= 1;
        self.0.range_slots.1.notify_one();
    }
}

impl Remote {
    fn new(reference: BucketRef) -> Remote {
        Remote {
            reference,
            client: Mutex::new(None),
            objects: RwLock::new(HashMap::new()),
            unconfirmed: RwLock::new(std::collections::HashSet::new()),
            down_until: Mutex::new(None),
            unreachable: AtomicBool::new(false),
            range_slots: (Mutex::new(0), std::sync::Condvar::new()),
        }
    }

    /// Wait for a turn to make a ranged request.
    fn range_slot(&self) -> RangeSlot<'_> {
        let mut n = lock(&self.range_slots.0);
        while *n >= RANGE_REQUESTS_AT_ONCE {
            n = self.range_slots.1.wait(n).unwrap_or_else(PoisonError::into_inner);
        }
        *n += 1;
        RangeSlot(self)
    }

    fn known(&self, key: &str) -> Option<ObjectInfo> {
        self.objects.read().unwrap_or_else(PoisonError::into_inner).get(key).cloned()
    }

    fn learn(&self, key: &str, info: ObjectInfo) {
        self.objects.write().unwrap_or_else(PoisonError::into_inner).insert(key.to_string(), info);
        self.confirm(key);
    }

    /// Take `info` from this computer's object index: used until the bucket says otherwise.
    fn recall(&self, key: &str, info: ObjectInfo) {
        self.objects.write().unwrap_or_else(PoisonError::into_inner).insert(key.to_string(), info);
        self.unconfirmed.write().unwrap_or_else(PoisonError::into_inner).insert(key.to_string());
    }

    fn unconfirmed(&self, key: &str) -> bool {
        self.unconfirmed.read().unwrap_or_else(PoisonError::into_inner).contains(key)
    }

    /// The bucket answered a request for `key` at the version kept.
    fn confirm(&self, key: &str) {
        if self.unconfirmed(key) {
            self.unconfirmed.write().unwrap_or_else(PoisonError::into_inner).remove(key);
        }
    }

    fn forget(&self, key: &str) {
        self.objects.write().unwrap_or_else(PoisonError::into_inner).remove(key);
        self.confirm(key);
    }
}

/// Why a request failed, before it is worded.
#[derive(Debug)]
pub(crate) enum Failure {
    Offline,
    /// This computer has no keys for the bucket ([`BUCKET_NO_KEYS`]): no request was made.
    NoKeys,
    Missing,
    /// The object changed (its ETag) while it was being read.
    Changed,
    Cancelled,
    Other(String),
}

impl Failure {
    fn of(e: Error) -> Failure {
        match e {
            Error::Offline(_) | Error::Connection(_) => Failure::Offline,
            Error::NotFound { .. } => Failure::Missing,
            Error::PreconditionFailed { .. } => Failure::Changed,
            Error::Cancelled => Failure::Cancelled,
            e => Failure::Other(sanitize(&e.to_string())),
        }
    }

    /// For people: the sentinels as they are, anything else with the photo's location as people see it.
    fn text(&self, shown: &str) -> String {
        match self {
            Failure::Offline => BUCKET_OFFLINE.to_string(),
            Failure::NoKeys => BUCKET_NO_KEYS.to_string(),
            Failure::Cancelled => BUCKET_CANCELLED.to_string(),
            Failure::Missing => format!("{shown}: no such object in the bucket"),
            Failure::Changed => format!("{shown}: the object changed in the bucket while it was being read"),
            Failure::Other(e) => format!("{shown}: {e}"),
        }
    }
}

/// `text` cut before anything that could be part of a signature or credential (the client never puts one in an
/// error, but a service's message is quoted as it came).
pub(crate) fn sanitize(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let cut = ["authorization", "x-amz-signature", "signature=", "x-amz-credential", "x-amz-security-token", "secret"]
        .iter()
        .filter_map(|m| lower.find(m))
        .min();
    match cut {
        Some(at) => format!("{}[…]", text.get(..at).unwrap_or("")),
        None => text.to_string(),
    }
}

thread_local! {
    /// The label of this thread's bucket requests (see [`BucketStore::labelled`]).
    static LABEL: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn current_label() -> String {
    LABEL.with(|l| l.borrow().clone()).unwrap_or_else(|| "other".into())
}

/// The session's bucket state. See the module docs.
pub struct BucketStore {
    refs: RwLock<HashMap<String, Arc<Remote>>>,
    connector: RwLock<Connector>,
    /// How a profile that isn't saved yet is reached ([`Self::check_profile`]). `None` once the connector was replaced
    /// (tests: an in-memory bucket): such a store never makes a real request with typed credentials.
    profile_connector: RwLock<Option<ProfileConnector>>,
    cache: Mutex<Cache>,
    counters: Arc<Counters>,
    activity: Activity,
    /// Downloads in flight: bytes done and total, by catalog path.
    downloads: Mutex<HashMap<String, (u64, u64)>>,
    /// One download per photo at a time: a second load waits for the first and then finds the file cached.
    inflight: Mutex<HashMap<String, Arc<Gate>>>,
    /// Originals that came onto this computer whole and that nobody has looked at yet ([`super::arrivals`]): their
    /// catalog paths, each once.
    arrivals: Mutex<Vec<String>>,
    ranged: Mutex<BTreeMap<String, RangedTally>>,
    routes: Mutex<HashMap<String, ProbeRoute>>,
    backoff: Mutex<Duration>,
    uploads: Mutex<Option<Arc<dyn UploadQueue>>>,
    /// The credentials file in use instead of [`super::credentials_path`] (tests, scripts that pass one).
    credentials: Mutex<Option<PathBuf>>,
    /// The library's references this computer hasn't approved: named in their refusals.
    unapproved: RwLock<Vec<String>>,
    /// The references this computer has no keys for, by id ([`Self::without_keys`]): found when one is first asked
    /// for, and looked at again only when the credentials file changed.
    keys: RwLock<HashMap<String, KeysMissing>>,
    /// Whether the credentials file says which references have keys here: not for a store whose connector was
    /// replaced (tests: an in-memory bucket needs none), unless it asks ([`Self::set_keys_checked`]).
    keys_checked: AtomicBool,
    /// How many times a reference without keys was logged (once per reference and change; tests count them).
    keys_logged: AtomicU64,
    /// Originals waiting for their upload ([`super::pending`]).
    pending: RwLock<PendingState>,
    /// References checked lately ([`Self::take_recent_check`]).
    checked: Mutex<HashMap<String, (Instant, usize, usize)>>,
    /// The largest original downloaded whole without asking ([`MAX_UNPROMPTED_DOWNLOAD_PER_FILE`]), and the most one
    /// action of several files downloads so ([`MAX_UNPROMPTED_DOWNLOAD_PER_FOLDER`]).
    unprompted_limits: (AtomicU64, AtomicU64),
    /// Whole downloads for grid thumbnails running now, and their turn ([`THUMBNAIL_DOWNLOADS`]).
    thumbnail_slots: (Mutex<usize>, std::sync::Condvar),
    /// The originals whose whole download was agreed to ([`DownloadsAllowed`]), by catalog path: how many hold each.
    allowed: Mutex<HashMap<String, usize>>,
    /// Descriptions read ahead of an import ([`BucketStore::probe_ahead`]), by catalog path, until it takes them.
    probed: Mutex<HashMap<String, ProbeInfo>>,
    /// The bytes of objects read in this session, by ranges and whole ([`BucketStore::bytes_read`]).
    read_bytes: AtomicU64,
    /// The bytes read of the objects an add is reading, by catalog path, between its readers
    /// ([`BucketStore::share_ranges`]).
    shared: Mutex<HashMap<String, SharedSpans>>,
    /// This computer's object index ([`super::objects`]): what earlier sessions learned of the objects.
    index: Arc<Mutex<super::objects::ObjectIndex>>,
    /// The paths whose kept entry turned out to be of an older version while they were being read, and was replaced
    /// by what the bucket says now: the read is worth one more try ([`BucketStore::take_refreshed`]).
    refreshed: Mutex<std::collections::HashSet<String>>,
}

/// The most bytes kept between the readers of objects being added ([`BucketStore::share_ranges`]).
pub const SHARED_RANGES_MAX: u64 = 512 << 20;

/// How long bytes kept for an add stay when nothing let go of them (an add that never made its thumbnails).
const SHARED_RANGES_AGE: Duration = Duration::from_secs(600);

/// One object's bytes between readers: of the version `etag`, by where they are in it.
struct SharedSpans {
    etag: String,
    spans: Spans,
    since: Instant,
}

impl SharedSpans {
    fn bytes(&self) -> u64 {
        self.spans.bytes()
    }
}

/// A reference this computer has no keys for: why, and where they were looked for. Never a value of the file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeysMissing {
    pub why: NoKeys,
    /// The section of the credentials file the reference reads with.
    pub profile: String,
    /// The credentials file.
    pub file: PathBuf,
    /// The file as it was when this was found: looked at again only once it changed.
    #[serde(skip)]
    stamp: FileStamp,
}

/// The whole originals an action would download: those not on this computer, with their sizes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadNeed {
    /// Catalog path and size: the object's as this computer knows it, else the one the catalog records for the
    /// photo; `None` when neither is known.
    pub files: Vec<(String, Option<u64>)>,
    /// The known sizes added up: at least this much is downloaded.
    pub bytes: u64,
}

impl DownloadNeed {
    /// The limit these downloads are over, of `per_file` and `per_folder` bytes: the total of an action on several
    /// files first (then every file waits for the answer), else one file larger than a single file may be.
    /// Under both, a file whose size isn't known still asks: it can't be counted, so it is never counted as nothing.
    pub fn over(&self, per_file: u64, per_folder: u64) -> Option<super::DownloadLimit> {
        if self.files.len() > 1 && self.bytes > per_folder {
            Some(super::DownloadLimit::PerFolder)
        } else if self.files.iter().any(|(_, size)| size.is_some_and(|n| n > per_file)) {
            Some(super::DownloadLimit::PerFile)
        } else if self.unknown() > 0 {
            Some(super::DownloadLimit::UnknownSize)
        } else {
            None
        }
    }

    /// How many of the files have no known size.
    pub fn unknown(&self) -> usize {
        self.files.iter().filter(|(_, size)| size.is_none()).count()
    }

    /// What a refusal for `limit` says of these downloads.
    pub fn confirm(&self, limit: super::DownloadLimit) -> super::ConfirmNeed {
        super::ConfirmNeed { files: self.files.len(), bytes: self.bytes, unknown: self.unknown(), limit }
    }
}

/// The whole downloads a person agreed to ([`BucketStore::allow_downloads`]): while this lives, these originals
/// download whatever their size.
pub struct DownloadsAllowed {
    store: Arc<BucketStore>,
    paths: Vec<String>,
}

impl Drop for DownloadsAllowed {
    fn drop(&mut self) {
        let mut allowed = lock(&self.store.allowed);
        for p in &self.paths {
            if let Some(n) = allowed.get_mut(p) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    allowed.remove(p);
                }
            }
        }
    }
}

/// The limits of a bounded whole download ([`BucketStore::thumbnail_original`], a download nobody agreed to).
struct Bound {
    /// At most this many bytes.
    max_bytes: u64,
    /// Only this version of the object (`If-Match`).
    etag: Option<String>,
}

/// What a check of a reference is remembered by: its id, read profile (which names the bucket) and prefix.
fn check_key(r: &BucketRef) -> String {
    format!("{}\n{}\n{}", r.id, r.read_profile.trim(), r.prefix)
}

/// A download's place in [`BucketStore::inflight`]: one download per photo at a time. The entry goes when the last
/// load waiting on it is done, however it ends (a failed or cancelled download too).
struct Inflight<'a> {
    store: &'a BucketStore,
    path: String,
    gate: Arc<Gate>,
    /// [`Gate::cancelled`] when this load joined.
    cancelled_before: u64,
}

/// What the loads of one photo's original wait on.
#[derive(Default)]
struct Gate {
    gate: Mutex<()>,
    /// How many of this photo's downloads the person stopped while loads were waiting here.
    cancelled: AtomicU64,
}

impl<'a> Inflight<'a> {
    fn join(store: &'a BucketStore, path: &str) -> Inflight<'a> {
        let gate = lock(&store.inflight).entry(path.to_string()).or_default().clone();
        let cancelled_before = gate.cancelled.load(Ordering::Acquire);
        Inflight { store, path: path.to_string(), gate, cancelled_before }
    }

    /// Whether the download this load waited behind was stopped by the person: the stop is for every load that was
    /// waiting for that original then, so none of them starts it again (a load that asks later does).
    fn cancelled_meanwhile(&self) -> bool {
        self.gate.cancelled.load(Ordering::Acquire) != self.cancelled_before
    }
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        let mut map = lock(&self.store.inflight);
        // (the map's and ours: nobody else waits on it)
        if map.get(&self.path).is_some_and(|g| Arc::ptr_eq(g, &self.gate) && Arc::strong_count(g) <= 2) {
            map.remove(&self.path);
        }
    }
}

/// A cached original held open by a load: it is not evicted until this drops.
pub struct Lease {
    store: Arc<BucketStore>,
    path: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        lock(&self.store.cache).release(&self.path);
    }
}

impl BucketStore {
    /// A store reporting its downloads on `activity`, reaching buckets through the credentials file.
    pub fn new(activity: Activity) -> BucketStore {
        let store = BucketStore::with_connector(activity, default_connector());
        store.set_profile_connector(default_profile_connector());
        store.set_keys_checked(true);
        store
    }

    pub fn with_connector(activity: Activity, connector: Connector) -> BucketStore {
        let mut cache = Cache::default();
        cache.set_limit(DEFAULT_LIMIT_MB.saturating_mul(1 << 20));
        BucketStore {
            refs: RwLock::new(HashMap::new()),
            connector: RwLock::new(connector),
            profile_connector: RwLock::new(None),
            cache: Mutex::new(cache),
            counters: Arc::new(Counters::new()),
            activity,
            downloads: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
            arrivals: Mutex::new(Vec::new()),
            ranged: Mutex::new(BTreeMap::new()),
            routes: Mutex::new(HashMap::new()),
            backoff: Mutex::new(OFFLINE_BACKOFF),
            uploads: Mutex::new(None),
            credentials: Mutex::new(None),
            unapproved: RwLock::new(Vec::new()),
            keys: RwLock::new(HashMap::new()),
            keys_checked: AtomicBool::new(false),
            keys_logged: AtomicU64::new(0),
            pending: RwLock::new(PendingState::default()),
            checked: Mutex::new(HashMap::new()),
            unprompted_limits: (AtomicU64::new(MAX_UNPROMPTED_DOWNLOAD_PER_FILE), AtomicU64::new(MAX_UNPROMPTED_DOWNLOAD_PER_FOLDER)),
            thumbnail_slots: (Mutex::new(0), std::sync::Condvar::new()),
            allowed: Mutex::new(HashMap::new()),
            probed: Mutex::new(HashMap::new()),
            read_bytes: AtomicU64::new(0),
            shared: Mutex::new(HashMap::new()),
            index: Arc::new(Mutex::new(super::objects::ObjectIndex::default())),
            refreshed: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Replace how references are reached (tests: an in-memory bucket). Connections made before are dropped, and typed
    /// credentials are no longer checked against a real service ([`Self::set_profile_connector`] says how instead).
    pub fn set_connector(&self, connector: Connector) {
        *self.connector.write().unwrap_or_else(PoisonError::into_inner) = connector;
        *self.profile_connector.write().unwrap_or_else(PoisonError::into_inner) = None;
        self.set_keys_checked(false);
        for r in self.refs.read().unwrap_or_else(PoisonError::into_inner).values() {
            *lock(&r.client) = None;
        }
    }

    /// Read credentials from `file` instead of [`super::credentials_path`]: the connector reaches buckets with its
    /// profiles from now on (replace it after this to use another).
    pub fn set_credentials_file(&self, file: PathBuf) {
        *lock(&self.credentials) = Some(file.clone());
        self.set_connector(super::object_store::connector_with_file(Some(file)));
        self.set_profile_connector(default_profile_connector());
        self.set_keys_checked(true);
    }

    /// Whether a reference whose profile isn't in the credentials file is refused as having no keys here
    /// ([`BUCKET_NO_KEYS`]) before its connector is asked. On for a real session; a test with an in-memory bucket
    /// turns it on to have that state.
    pub fn set_keys_checked(&self, on: bool) {
        self.keys_checked.store(on, Ordering::Relaxed);
        if !on {
            self.keys.write().unwrap_or_else(PoisonError::into_inner).clear();
        }
    }

    /// Whether the credentials file has the section `profile` that reference `id` reads with: `Some` when this
    /// computer has no keys for it (no file, or no such section). The file is read once; after that only its date and
    /// length are looked at, and it is read again when they changed. One log line per reference per change.
    fn keys_now(&self, id: &str, profile: &str) -> Option<NoKeys> {
        if !self.keys_checked.load(Ordering::Relaxed) {
            return None;
        }
        let file = self.credentials_file()?;
        let stamp = file_stamp(&file);
        let same = |k: &KeysMissing| k.file == file && k.profile == profile;
        if let Some(k) = self.keys.read().unwrap_or_else(PoisonError::into_inner).get(id)
            && same(k)
            && k.stamp == stamp
        {
            return Some(k.why);
        }
        let why = missing_keys(&file, profile);
        let mut keys = self.keys.write().unwrap_or_else(PoisonError::into_inner);
        match why {
            Some(why) => {
                if !keys.get(id).is_some_and(|k| same(k) && k.why == why) {
                    // (once per reference and change, never per photo: the path and the section's name, no value)
                    self.keys_logged.fetch_add(1, Ordering::Relaxed);
                    match why {
                        NoKeys::NoFile => log::warn!("bucket `{id}`: this computer has no keys for it (no credentials file at {})", file.display()),
                        NoKeys::NoSection => {
                            log::warn!("bucket `{id}`: this computer has no keys for it (no profile [{profile}] in {})", file.display())
                        }
                    }
                }
                keys.insert(id.to_string(), KeysMissing { why, profile: profile.to_string(), file, stamp });
            }
            None => {
                if keys.remove(id).is_some() {
                    log::info!("bucket `{id}`: its keys are on this computer now");
                }
            }
        }
        why
    }

    /// How many log lines said a reference has no keys here.
    #[cfg(test)]
    pub(crate) fn keys_logged(&self) -> u64 {
        self.keys_logged.load(Ordering::Relaxed)
    }

    /// Why this computer has no keys for reference `id`, as last found (memory only: no file is read): `None` when it
    /// has them, or nothing was asked of the reference yet.
    pub fn without_keys(&self, id: &str) -> Option<KeysMissing> {
        let keys = self.keys.read().unwrap_or_else(PoisonError::into_inner);
        if keys.is_empty() { None } else { keys.get(id).cloned() }
    }

    /// Whether any reference is known to have no keys on this computer (memory only).
    pub fn any_without_keys(&self) -> bool {
        !self.keys.read().unwrap_or_else(PoisonError::into_inner).is_empty()
    }

    /// Look at the credentials file for reference `r` now (no request): why this computer has no keys for it, if it
    /// has none. For a command that reads the file anyway (`bucket.references`), and for a reference not in use yet.
    pub fn look_for_keys(&self, r: &BucketRef) -> Option<NoKeys> {
        self.keys_now(&r.id, &r.read_profile)
    }

    /// Look again for the keys of the references that had none (the credentials file may have changed: a stat each,
    /// the file read only when it did). Whether any has its keys now: its photos can be asked for again.
    pub fn refresh_keys(&self) -> bool {
        let had: Vec<(String, String)> =
            self.keys.read().unwrap_or_else(PoisonError::into_inner).iter().map(|(id, k)| (id.clone(), k.profile.clone())).collect();
        let mut found = false;
        for (id, profile) in had {
            found |= self.keys_now(&id, &profile).is_none();
        }
        found
    }

    /// How a profile that isn't in the credentials file yet is reached ([`Self::check_profile`]).
    pub fn set_profile_connector(&self, connector: ProfileConnector) {
        *self.profile_connector.write().unwrap_or_else(PoisonError::into_inner) = Some(connector);
    }

    /// The credentials file the store reads: the one set, else [`super::credentials_path`].
    pub fn credentials_file(&self) -> Option<PathBuf> {
        lock(&self.credentials).clone().or_else(super::credentials_path)
    }

    /// How long an unreachable bucket is left alone ([`OFFLINE_BACKOFF`]; tests shorten it).
    pub fn set_backoff(&self, d: Duration) {
        *lock(&self.backoff) = d;
    }

    pub fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }

    /// Use `refs` (a library was opened, a reference added or removed). A reference that did not change keeps what is
    /// known of its objects and its connection.
    pub fn set_references(&self, refs: &[BucketRef]) {
        let mut map = self.refs.write().unwrap_or_else(PoisonError::into_inner);
        let old = std::mem::take(&mut *map);
        for r in refs {
            let kept = old.get(&r.id).filter(|o| o.reference == *r).cloned();
            map.insert(r.id.clone(), kept.unwrap_or_else(|| Arc::new(Remote::new(r.clone()))));
        }
    }

    /// The ids of the library's references that wait for this computer's approval (not in use: no request).
    pub fn set_unapproved(&self, ids: &[String]) {
        *self.unapproved.write().unwrap_or_else(PoisonError::into_inner) = ids.to_vec();
        // (what was known of the keys of a reference that is gone, or reads with another profile now, goes with it)
        let refs = self.refs.read().unwrap_or_else(PoisonError::into_inner);
        let mut keys = self.keys.write().unwrap_or_else(PoisonError::into_inner);
        keys.retain(|id, k| match refs.get(id) {
            Some(r) => r.reference.read_profile == k.profile,
            None => ids.contains(id),
        });
    }

    pub fn references(&self) -> Vec<BucketRef> {
        let mut v: Vec<BucketRef> = self.refs.read().unwrap_or_else(PoisonError::into_inner).values().map(|r| r.reference.clone()).collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// Use the cache folder `dir` (`None`: none known; nothing is cached) and a limit of `limit_mb` MB.
    pub fn configure_cache(&self, dir: Option<PathBuf>, limit_mb: u64) {
        let mut c = lock(&self.cache);
        c.set_limit(limit_mb.saturating_mul(1 << 20));
        if let Some(d) = dir {
            c.open(d);
        }
        let _ = c.evict_to_limit("");
        let used = c.dir().map(Path::to_path_buf);
        drop(c);
        if let Some(d) = used {
            lock(&self.index).open(&d);
            // The index file (up to hundreds of MB) is never read or parsed on the window's thread, where a library
            // opens: there a worker reads it, and until it has, a size not known here comes from the catalog
            // ([`Self::download_need`]) and a read asks the bucket.
            if super::on_window_thread() {
                let index = self.index.clone();
                let started = std::thread::Builder::new().name("lc-bucket-objects".into()).spawn(move || load_index(&index));
                if let Err(e) = started {
                    log::warn!("bucket cache: the object index is read later ({e})");
                }
            } else {
                load_index(&self.index);
            }
        }
        self.save_cache();
    }

    /// What is known of `key`: said by the bucket in this session, else kept in this computer's object index (which
    /// no request has confirmed yet). No request.
    fn known(&self, remote: &Remote, key: &str) -> Option<ObjectInfo> {
        if let Some(o) = remote.known(key) {
            return Some(o);
        }
        let rec = lock(&self.index).get(&remote.reference, key)?;
        let source = rec.sha256_source.as_deref().and_then(Sha256Source::parse);
        let sha256 = rec
            .sha256
            .zip(source)
            .filter(|(v, _)| lightcraft_bucket::is_sha256_hex(v))
            // (the provider's is the content by definition, whatever the file says)
            .map(|(value, source)| Sha256Info { value, source, verified: rec.sha256_verified || source == Sha256Source::Provider });
        let info = ObjectInfo {
            size: rec.size,
            etag: rec.etag,
            last_modified: rec.modified.and_then(|t| chrono::DateTime::from_timestamp(t, 0)),
            sha256,
            sha256_warning: rec.sha256_warning,
            sha256_refuted: rec.sha256_refuted,
        };
        remote.recall(key, info.clone());
        Some(info)
    }

    /// The bucket said `info` of `key`: kept for this session and in this computer's object index.
    fn learn(&self, remote: &Remote, key: &str, info: ObjectInfo) {
        let rec = super::objects::Rec {
            size: info.size,
            etag: info.etag.clone(),
            modified: info.last_modified.map(|t| t.timestamp()),
            seen: 0,
            sha256: info.sha256.as_ref().map(|s| s.value.clone()),
            sha256_source: info.sha256.as_ref().map(|s| s.source.name().to_string()),
            sha256_verified: info.sha256.as_ref().is_some_and(|s| s.verified),
            sha256_warning: info.sha256_warning.clone(),
            sha256_refuted: info.sha256_refuted.clone(),
        };
        lock(&self.index).put(&remote.reference, key, rec);
        remote.learn(key, info);
    }

    /// What a `HEAD` or a `GET` (`meta`) says of `key`, with its SHA-256 as the bucket holds it
    /// ([`lightcraft_bucket::content_sha256`]: the provider's checksum, else its metadata, else its name in the
    /// uploader's layout) and what this computer already found out about that same version of the object: a writer's
    /// word a download confirmed stays confirmed, one a download showed false stays dropped.
    fn said(&self, remote: &Remote, key: &str, meta: &lightcraft_bucket::ObjectMeta) -> ObjectInfo {
        let claim = lightcraft_bucket::content_sha256(meta, lightcraft_bucket_upload::sha256_of_key(key).as_deref());
        let mut info = ObjectInfo {
            size: meta.size,
            etag: meta.etag.clone(),
            last_modified: meta.last_modified,
            sha256: claim.sha256.map(|c| Sha256Info { verified: c.source == Sha256Source::Provider, value: c.value, source: c.source }),
            sha256_warning: claim.warning,
            sha256_refuted: None,
        };
        let before = self.known(remote, key).filter(|o| !o.etag.is_empty() && o.etag == info.etag);
        if let Some(before) = before {
            let provisional = info.sha256.as_ref().is_some_and(|s| s.source != Sha256Source::Provider);
            if provisional && before.sha256_refuted.as_ref() == info.sha256.as_ref().map(|s| &s.value) {
                info.sha256_warning = info.sha256.take().map(|s| refuted_text(s.source));
                info.sha256_refuted = before.sha256_refuted;
            } else if let (Some(now), Some(was)) = (&mut info.sha256, &before.sha256) {
                now.verified |= was.verified && was.value == now.value;
            } else if info.sha256.is_none() && before.sha256.as_ref().is_some_and(|s| s.source == Sha256Source::Download) {
                // (the bucket says nothing of it: what a whole download of this same version was hashed to stays)
                info.sha256 = before.sha256;
            }
        }
        info
    }

    /// What a listing says of `key` (no SHA-256 of its own): what is already known of that same version is kept,
    /// else only the object's name can say what it holds.
    fn listed(&self, remote: &Remote, key: &str, size: u64, etag: &str, last_modified: Option<chrono::DateTime<chrono::Utc>>) -> ObjectInfo {
        if let Some(before) = self.known(remote, key).filter(|o| !o.etag.is_empty() && o.etag == etag) {
            return ObjectInfo { size, last_modified: last_modified.or(before.last_modified), ..before };
        }
        let sha256 = lightcraft_bucket_upload::sha256_of_key(key).map(|value| Sha256Info { value, source: Sha256Source::Name, verified: false });
        ObjectInfo { size, etag: etag.to_string(), last_modified, sha256, ..ObjectInfo::default() }
    }

    /// The SHA-256 of `path`'s object as its bucket holds it, and why there is none when the bucket says one that
    /// isn't used: from what is known of the object (this session, else this computer's object index). No request.
    pub fn sha256_of(&self, path: &str) -> (Option<Sha256Info>, Option<String>) {
        let known = Location::parse(path).and_then(|l| self.remote(&l.reference).ok().and_then(|remote| self.known(&remote, &l.key)));
        known.map_or((None, None), |o| (o.sha256, o.sha256_warning))
    }

    /// What was known of `key` no longer holds (it changed or is gone): asked for afresh next time.
    fn forget(&self, remote: &Remote, key: &str) {
        lock(&self.index).remove(&remote.reference, key);
        remote.forget(key);
    }

    /// Write this computer's object index now, when something in it changed: after an add, a listing, a download.
    /// The file work is done without the index's lock.
    pub fn flush_objects(&self) {
        if !super::on_window_thread() {
            load_index(&self.index);
        }
        let plan = lock(&self.index).begin_write();
        if let Some(plan) = plan {
            let done = plan.run();
            lock(&self.index).end_write(done);
        }
    }

    /// [`Self::flush_objects`] when the last write was a while ago, and never on the window's thread.
    fn flush_objects_if_due(&self) {
        if !super::on_window_thread() && lock(&self.index).due() {
            self.flush_objects();
        }
    }

    /// The bytes of objects this store has read so far, by ranged reads and whole downloads: an activity row takes the
    /// difference over its work (`bucketAdd`'s "… read"). Counted here, for any object store.
    pub fn bytes_read(&self) -> u64 {
        self.read_bytes.load(Ordering::Relaxed)
    }

    /// Whether a read of `path` failed because the entry kept of it was of an older version, which has been replaced
    /// by what the bucket says now: told once, to whoever tries the read again.
    pub fn take_refreshed(&self, path: &str) -> bool {
        lock(&self.refreshed).remove(path)
    }

    /// Write the cache's index: the file work (a lock another process may hold, a synced write) is done without the
    /// cache's lock, which the grid takes for every photo it draws.
    fn save_cache(&self) {
        let plan = lock(&self.cache).begin_save();
        if let Some(plan) = plan {
            let done = plan.run();
            lock(&self.cache).end_save(done);
        }
    }

    fn remote(&self, id: &str) -> Result<Arc<Remote>, String> {
        if let Some(r) = self.refs.read().unwrap_or_else(PoisonError::into_inner).get(id) {
            return Ok(r.clone());
        }
        if self.unapproved.read().unwrap_or_else(PoisonError::into_inner).iter().any(|u| u == id) {
            return Err(format!(
                "bucket reference `{id}` of this library isn't approved on this computer: connect it here first (bucket.approve or bucket.connect)"
            ));
        }
        Err(format!("this library has no bucket reference `{id}` (bucket.references lists them)"))
    }

    /// `path` as people see it (`s3://bucket/key`).
    pub fn display(&self, path: &str) -> String {
        super::display_path(&self.references(), path)
    }

    /// Run `f` with this thread's bucket requests labelled `label` (for `bucket.stats`).
    pub fn labelled<R>(&self, label: &str, f: impl FnOnce() -> R) -> R {
        let _scope = self.counters.scope(label);
        let was = LABEL.with(|l| l.replace(Some(label.to_string())));
        let r = f();
        LABEL.with(|l| *l.borrow_mut() = was);
        r
    }

    /// One request to `remote`'s bucket: refused at once while it is in its backoff; an unreachable answer starts one.
    fn call<T>(&self, remote: &Remote, f: impl FnOnce(&dyn ObjectStore) -> Result<T, Error>) -> Result<T, Failure> {
        super::off_window_thread("a request").map_err(Failure::Other)?;
        if lock(&remote.down_until).is_some_and(|t| Instant::now() < t) {
            return Err(Failure::Offline);
        }
        let client = {
            let mut c = lock(&remote.client);
            match c.as_ref() {
                Some(c) => c.clone(),
                None => {
                    // (no keys here: said as that, once, instead of the connector's refusal for every photo)
                    if self.keys_now(&remote.reference.id, &remote.reference.read_profile).is_some() {
                        return Err(Failure::NoKeys);
                    }
                    let connector = self.connector.read().unwrap_or_else(PoisonError::into_inner).clone();
                    let made = connector(&remote.reference, &self.counters).map_err(|e| Failure::Other(sanitize(&e)))?;
                    *c = Some(made.clone());
                    made
                }
            }
        };
        match f(&*client) {
            Ok(v) => {
                remote.unreachable.store(false, Ordering::Relaxed);
                *lock(&remote.down_until) = None;
                Ok(v)
            }
            Err(e) => {
                let failure = Failure::of(e);
                if matches!(failure, Failure::Offline) {
                    remote.unreachable.store(true, Ordering::Relaxed);
                    *lock(&remote.down_until) = Some(Instant::now() + *lock(&self.backoff));
                }
                Err(failure)
            }
        }
    }

    /// Whether reference `id` is in its offline backoff now.
    pub fn in_backoff(&self, id: &str) -> bool {
        self.remote(id).is_ok_and(|r| lock(&r.down_until).is_some_and(|t| Instant::now() < t))
    }

    /// End reference `id`'s offline backoff now (a person asked to try again): the next request goes out. It stays
    /// marked unreachable until a request reaches it.
    pub fn try_again(&self, id: &str) {
        if let Ok(r) = self.remote(id) {
            *lock(&r.down_until) = None;
        }
    }

    /// What is known of `l`'s object: from a listing or an earlier `HEAD`, else a `HEAD` now.
    fn object(&self, remote: &Remote, l: &Location) -> Result<ObjectInfo, Failure> {
        if !lightcraft_bucket::valid_key(&l.key) {
            return Err(Failure::Other(UNSAFE_KEY.into()));
        }
        if let Some(o) = self.known(remote, &l.key) {
            return Ok(o);
        }
        let meta = self.call(remote, |c| c.head(&l.key))?.ok_or(Failure::Missing)?;
        let info = self.said(remote, &l.key, &meta);
        self.learn(remote, &l.key, info.clone());
        self.flush_objects_if_due();
        Ok(info)
    }

    /// [`Self::object`] by catalog path, worded for people.
    pub fn object_info(&self, path: &str) -> Result<ObjectInfo, String> {
        let l = Location::parse(path).ok_or_else(|| format!("{path}: not a bucket location"))?;
        let remote = self.remote(&l.reference)?;
        self.object(&remote, &l).map_err(|f| f.text(&self.display(path)))
    }

    /// One page of reference `id`'s listing under `prefix` (folders by `/` when `delimiter`); its objects' sizes and
    /// ETags are kept for the photos' later reads.
    pub fn list(&self, id: &str, prefix: &str, delimiter: Option<char>, continuation: Option<&str>) -> Result<ListPage, String> {
        let remote = self.remote(id)?;
        let page = self
            .labelled("list", || self.call(&remote, |c| c.list(prefix, delimiter, continuation)))
            .map_err(|f| f.text(&remote.reference.display(prefix)))?;
        for o in &page.objects {
            let info = self.listed(&remote, &o.key, o.size, &o.etag, o.last_modified);
            self.learn(&remote, &o.key, info);
        }
        Ok(page)
    }

    /// Every page of [`Self::list`], up to `max` objects and `max` folders, over at most [`MAX_LIST_PAGES`] pages
    /// (`truncated` when there were more). A listing that hands back a continuation token it gave before is an error:
    /// a service (or something in between) that does that would be followed forever.
    pub fn list_all(&self, id: &str, prefix: &str, delimiter: Option<char>, max: usize) -> Result<(ListPage, bool), String> {
        let mut all = ListPage::default();
        let mut token: Option<String> = None;
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let page = self.list(id, prefix, delimiter, token.as_deref())?;
            all.objects.extend(page.objects);
            all.common_prefixes.extend(page.common_prefixes);
            all.skipped_keys += page.skipped_keys;
            token = page.next_token;
            if all.objects.len() >= max || all.common_prefixes.len() >= max {
                let more = token.is_some() || all.objects.len() > max || all.common_prefixes.len() > max;
                all.objects.truncate(max);
                all.common_prefixes.truncate(max);
                return Ok((all, more));
            }
            match &token {
                None => return Ok((all, false)),
                Some(t) if !seen.insert(t.clone()) => {
                    let shown = self.remote(id).map(|r| r.reference.display(prefix)).unwrap_or_default();
                    return Err(format!("{shown}: the listing repeated a continuation token (stopped)"));
                }
                Some(_) => {}
            }
        }
        Ok((all, token.is_some()))
    }

    /// Check `r` can be reached and read: one page of its listing at its prefix, with a connection of its own (the
    /// reference need not be in use).
    pub fn check_reference(&self, r: &BucketRef) -> Result<ListPage, String> {
        super::off_window_thread("a check of a reference")?;
        let connector = self.connector.read().unwrap_or_else(PoisonError::into_inner).clone();
        let client = connector(r, &self.counters).map_err(|e| sanitize(&e))?;
        let page = self.labelled("list", || client.list(&r.prefix, Some('/'), None)).map_err(|e| match Failure::of(e) {
            Failure::Offline => BUCKET_OFFLINE.to_string(),
            f => f.text(&r.display(&r.prefix)),
        })?;
        lock(&self.checked).insert(check_key(r), (Instant::now(), page.common_prefixes.len(), page.objects.len()));
        Ok(page)
    }

    /// Check credentials a person typed, before they are saved anywhere: one page of the listing of `profile`'s bucket
    /// at `prefix`, with a connection of its own. The folders and objects seen. The profile is used for this one
    /// request and kept nowhere; a refusal names the bucket as people see it and never a key.
    pub fn check_profile(&self, profile: &lightcraft_bucket::Profile, prefix: &str) -> Result<(usize, usize), String> {
        super::off_window_thread("a check of credentials")?;
        let connector = self.profile_connector.read().unwrap_or_else(PoisonError::into_inner).clone();
        let connector = connector.ok_or("this session's buckets are not reached with typed credentials")?;
        let client = connector(profile, &self.counters).map_err(|e| sanitize(&e))?;
        let shown = format!("{}{}/{prefix}", profile.provider.capabilities().display_scheme, profile.bucket);
        let page = self.labelled("list", || client.list(prefix, Some('/'), None)).map_err(|e| match Failure::of(e) {
            Failure::Offline => BUCKET_OFFLINE.to_string(),
            f => f.text(&shown),
        })?;
        Ok((page.common_prefixes.len(), page.objects.len()))
    }

    /// Save `profile` (credentials a person typed, checked with [`Self::check_profile`]) in the credentials file this
    /// store reads, as a new section named after `wanted` (`wanted-2`… when that name is taken: a section there is
    /// never overwritten), and answer the section's name. `seen` is what the check listed for the connection `id` at
    /// `prefix`: `bucket.connect` with the new profile then lists nothing again ([`Self::take_recent_check`]).
    ///
    /// A plain function on purpose, not a command: commands are logged, recorded and open to automation, and a
    /// secret goes through none of them.
    pub fn save_profile(
        &self,
        wanted: &str,
        profile: &lightcraft_bucket::Profile,
        id: &str,
        prefix: &str,
        seen: (usize, usize),
    ) -> Result<String, String> {
        let file = self.credentials_file().ok_or("no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS")?;
        let name = lightcraft_bucket::profile_name_from(wanted);
        // (the error names the file and the profile, never a value)
        let saved = lightcraft_bucket::save_profile(&file, &name, profile, lightcraft_bucket::IfTaken::Rename).map_err(|e| e.to_string())?;
        let r = BucketRef { id: id.to_string(), read_profile: saved.clone(), prefix: prefix.to_string(), ..Default::default() };
        lock(&self.checked).insert(check_key(&r), (Instant::now(), seen.0, seen.1));
        Ok(saved)
    }

    /// Save `profile` (credentials a person typed for reference `r`, checked with [`Self::check_profile`]) in the
    /// credentials file this store reads, as the section `r` reads with (its `readProfile`), and with `also_write`
    /// as the section it uploads with too, when that is another one. Refused before anything is written: a profile
    /// that doesn't reach the bucket `r` records (the rule every connection is made under,
    /// [`super::object_store::profile_matches`]), and a section of either name that is already in the file (it is
    /// left as it is: this adds keys that are missing, it replaces none).
    ///
    /// A plain function on purpose, not a command, as [`Self::save_profile`]. It approves nothing: a reference this
    /// computer hasn't approved still waits for `bucket.approve`.
    pub fn save_keys(&self, r: &BucketRef, profile: &lightcraft_bucket::Profile, also_write: bool) -> Result<(), String> {
        super::object_store::profile_matches(r, &r.read_profile, profile)?;
        let file = self.credentials_file().ok_or("no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS")?;
        let write = r.write_profile.as_deref().map(str::trim).filter(|w| also_write && !w.is_empty() && *w != r.read_profile);
        let taken = |name: &str| format!("the credentials file {} already has a profile [{name}]: it was left as it is", file.display());
        // (both names before either is written: section names only, never a value of the file)
        let names = match std::fs::read_to_string(&file) {
            Ok(text) => lightcraft_bucket::profile_names(&text).map_err(|e| format!("credentials: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("credentials: {}: {e}", file.display())),
        };
        if let Some(name) = [Some(r.read_profile.as_str()), write].into_iter().flatten().find(|n| names.iter().any(|t| t == n)) {
            return Err(taken(name));
        }
        for name in [Some(r.read_profile.as_str()), write].into_iter().flatten() {
            // (written since: still refused, by the writer)
            lightcraft_bucket::save_profile(&file, name, profile, lightcraft_bucket::IfTaken::Refuse).map_err(|e| {
                let e = e.to_string();
                if e.contains("already has a profile") { taken(name) } else { e }
            })?;
        }
        self.refresh_keys();
        Ok(())
    }

    /// A check of `r` ([`Self::check_reference`], with its read profile, bucket and prefix) that succeeded in the last
    /// two minutes, taken (once): its folders and objects. `bucket.connect` uses it instead of listing again, so a
    /// window that checked off its UI thread doesn't list on it.
    pub fn take_recent_check(&self, r: &BucketRef) -> Option<(usize, usize)> {
        let mut c = lock(&self.checked);
        c.retain(|_, (at, _, _)| at.elapsed() < Duration::from_secs(120));
        c.remove(&check_key(r)).map(|(_, f, o)| (f, o))
    }

    /// Downloads in flight or waited on (tests: none is left behind).
    #[cfg(test)]
    pub(crate) fn inflight_len(&self) -> usize {
        lock(&self.inflight).len()
    }

    /// Whether `path`'s original is on this computer: waiting for its upload, or in the cache (memory only: no file
    /// system or network call).
    pub fn is_local(&self, path: &str) -> bool {
        self.pending.read().unwrap_or_else(PoisonError::into_inner).items.contains_key(path) || lock(&self.cache).contains(path)
    }

    /// `path`'s original on this computer: the one waiting for its upload (never removed before its upload is
    /// verified), else the cached one, marked used and held while the lease lives.
    pub fn local_file(self: &Arc<Self>, path: &str) -> Option<(PathBuf, Lease)> {
        if let Some(item) = self.pending.read().unwrap_or_else(PoisonError::into_inner).items.get(path)
            && item.file.is_file()
        {
            return Some((item.file.clone(), Lease { store: self.clone(), path: String::new() }));
        }
        let mut c = lock(&self.cache);
        let file = c.touch(path)?;
        c.lease(path);
        Some((file, Lease { store: self.clone(), path: path.to_string() }))
    }

    /// `path`'s original as a local file: the cached one, else downloaded now when this thread may
    /// ([`super::downloads_allowed`]) and it needs no agreement ([`Self::fetch`]), else [`BUCKET_REMOTE`].
    pub fn original(self: &Arc<Self>, path: &str) -> Result<(PathBuf, Lease), String> {
        if let Some(local) = self.local_file(path) {
            return Ok(local);
        }
        if !super::downloads_allowed() {
            return Err(BUCKET_REMOTE.to_string());
        }
        self.fetch(path)
    }

    /// The largest single original downloaded whole without the person agreeing first, and the most bytes one action
    /// of several files downloads so (0: always ask).
    pub fn set_max_unprompted_download(&self, per_file: u64, per_folder: u64) {
        self.unprompted_limits.0.store(per_file, Ordering::Relaxed);
        self.unprompted_limits.1.store(per_folder, Ordering::Relaxed);
    }

    /// The limits in bytes: per file, per action of several files.
    pub fn max_unprompted_download(&self) -> (u64, u64) {
        (self.unprompted_limits.0.load(Ordering::Relaxed), self.unprompted_limits.1.load(Ordering::Relaxed))
    }

    /// Which of this computer's limits the downloads `need` are over, if any: the person is asked first.
    pub fn limit_hit(&self, need: &DownloadNeed) -> Option<super::DownloadLimit> {
        let (per_file, per_folder) = self.max_unprompted_download();
        need.over(per_file, per_folder)
    }

    /// A person agreed to download the originals at `paths` whole: until the answer is dropped they download whatever
    /// their size.
    pub fn allow_downloads(self: &Arc<Self>, paths: &[String]) -> DownloadsAllowed {
        let mut allowed = lock(&self.allowed);
        for p in paths {
            *allowed.entry(p.clone()).or_default() += 1;
        }
        DownloadsAllowed { store: self.clone(), paths: paths.to_vec() }
    }

    fn download_allowed(&self, path: &str) -> bool {
        lock(&self.allowed).contains_key(path)
    }

    /// What an action on the originals at `paths` would download whole: those not on this computer and not agreed to
    /// already, with their sizes. A size is the object's as known here (from a listing or an earlier read, kept in
    /// this computer's object index; off the window's thread asked for now when it isn't), else `catalog_size`: what
    /// the catalog records for the photo, which every computer that opens the library has (so a second computer, a
    /// new cache folder or an index past its cap still counts). Neither known: the file has no size, and is never
    /// counted as 0 ([`DownloadNeed::over`]: such an action asks).
    pub fn download_need(&self, paths: &[String], catalog_size: &dyn Fn(&str) -> Option<u64>) -> DownloadNeed {
        let mut need = DownloadNeed::default();
        let mut seen = std::collections::HashSet::new();
        for path in paths {
            if !seen.insert(path.as_str()) || self.is_local(path) || self.download_allowed(path) {
                continue;
            }
            let Some(l) = Location::parse(path) else { continue };
            let Ok(remote) = self.remote(&l.reference) else { continue };
            let size = if super::on_window_thread() {
                self.known(&remote, &l.key).map(|o| o.size)
            } else {
                self.labelled(&format!("original:{}", l.extension()), || self.object(&remote, &l)).ok().map(|o| o.size)
            };
            let size = size.or_else(|| catalog_size(path));
            need.bytes = need.bytes.saturating_add(size.unwrap_or(0));
            need.files.push((path.clone(), size));
        }
        need
    }

    /// The rule for an action that downloads the originals at `paths` whole: one of them larger than a single file may
    /// be, or (several files) more in all than one action may download ([`Self::limit_hit`]), needs the person's
    /// agreement first. `agreed` (the action's `allowDownloads`): they download whatever their size while the answer
    /// lives. Otherwise, over a limit, the refusal ([`super::confirm_text`]: how many, how many bytes and which
    /// limit), and nothing is downloaded.
    pub fn confirm_downloads(
        self: &Arc<Self>,
        paths: &[String],
        catalog_size: &dyn Fn(&str) -> Option<u64>,
        agreed: bool,
    ) -> Result<Option<DownloadsAllowed>, super::ConfirmNeed> {
        let need = self.download_need(paths, catalog_size);
        if agreed {
            let paths: Vec<String> = need.files.into_iter().map(|(p, _)| p).collect();
            return Ok(Some(self.allow_downloads(&paths)));
        }
        if let Some(limit) = self.limit_hit(&need) {
            return Err(need.confirm(limit));
        }
        Ok(None)
    }

    /// The bound of a whole download of `path` nobody agreed to: at most this computer's limit for one file; the refusal
    /// ([`super::confirm_text`]) when the object is larger. `None`: agreed to ([`Self::allow_downloads`]), no bound.
    fn unprompted_bound(&self, path: &str) -> Result<Option<Bound>, String> {
        if self.download_allowed(path) {
            return Ok(None);
        }
        let limit = self.max_unprompted_download().0;
        let l = Location::parse(path).ok_or_else(|| format!("{path}: not a bucket location"))?;
        let remote = self.remote(&l.reference)?;
        let info = self
            .labelled(&format!("original:{}", l.extension()), || self.object(&remote, &l))
            .map_err(|f| f.text(&remote.reference.display(&l.key)))?;
        if info.size > limit {
            return Err(super::ConfirmNeed { files: 1, bytes: info.size, unknown: 0, limit: super::DownloadLimit::PerFile }.text());
        }
        Ok(Some(Bound { max_bytes: limit, etag: None }))
    }

    /// `path`'s original for a thumbnail that has no stored thumbnail and no ranged route. Outside a grid thumbnail's
    /// job: as [`Self::original`] (never on the window's thread). In a grid thumbnail's job
    /// ([`super::for_grid_thumbnail`]) each cell is an action of its own: the original is downloaded whole into the
    /// cache of originals (counted as `thumbnail:whole`) only when it is no larger than this computer allows without
    /// asking (the limit for one file, [`Self::max_unprompted_download`]), [`THUMBNAIL_DOWNLOADS`] at a time, only the object version that was
    /// sized (`If-Match`) and never more bytes than that. Otherwise [`BUCKET_REMOTE`] (not downloaded).
    pub fn thumbnail_original(self: &Arc<Self>, path: &str) -> Result<(PathBuf, Lease), String> {
        if let Some(local) = self.local_file(path) {
            return Ok(local);
        }
        if !super::thumbnail_downloads_allowed() {
            // (not a grid thumbnail: an interactive load downloads as any original does; anything else doesn't)
            if super::downloads_allowed() {
                return self.fetch(path);
            }
            return Err(BUCKET_REMOTE.to_string());
        }
        let limit = self.max_unprompted_download().0;
        let l = Location::parse(path).ok_or_else(|| format!("{path}: not a bucket location"))?;
        let remote = self.remote(&l.reference)?;
        // (the size and version: listed when the photo was added, else one HEAD)
        let info = self.labelled("thumbnail:whole", || self.object(&remote, &l)).map_err(|f| f.text(&remote.reference.display(&l.key)))?;
        if info.size > limit {
            return Err(BUCKET_REMOTE.to_string());
        }
        let (count, turn) = &self.thumbnail_slots;
        let mut n = lock(count);
        let deadline = Instant::now() + THUMBNAIL_TURN_WAIT;
        while *n >= THUMBNAIL_DOWNLOADS {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(BUCKET_REMOTE.to_string());
            }
            n = turn.wait_timeout(n, left).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
        *n += 1;
        drop(n);
        // (what this computer kept from an earlier session may be of an older version)
        let recalled = remote.unconfirmed(&l.key);
        let bound = Bound { max_bytes: info.size.min(limit), etag: Some(info.etag.clone()).filter(|e| !e.is_empty()) };
        let mut got = self.fetch_as(path, Some("thumbnail:whole"), Some(&bound));
        if got.is_err() && recalled && remote.known(&l.key).is_none() {
            // it was: the bucket is asked what the object is now, and it is downloaded when that still fits
            got = match self.labelled("thumbnail:whole", || self.object(&remote, &l)) {
                Ok(now) if now.size <= limit => {
                    let bound = Bound { max_bytes: now.size, etag: Some(now.etag.clone()).filter(|e| !e.is_empty()) };
                    self.fetch_as(path, Some("thumbnail:whole"), Some(&bound))
                }
                Ok(_) => Err(BUCKET_REMOTE.to_string()),
                Err(f) => Err(f.text(&remote.reference.display(&l.key))),
            };
        }
        *lock(count) -= 1;
        turn.notify_one();
        got
    }

    /// Download `path`'s original into the cache now (whatever the thread), with a cancellable row on the activity
    /// stack (`bucketDownload`, in bytes); the cached file when it is there already. A cancelled or failed download
    /// leaves no file and no cache entry. One larger than this computer allows without asking
    /// ([`Self::max_unprompted_download`]) is refused ([`super::confirm_text`]) unless it was agreed to
    /// ([`Self::allow_downloads`], [`Self::confirm_downloads`]); one nobody agreed to never takes more bytes than that.
    pub fn fetch(self: &Arc<Self>, path: &str) -> Result<(PathBuf, Lease), String> {
        if let Some(local) = self.local_file(path) {
            return Ok(local);
        }
        super::off_window_thread("a download")?;
        let bound = self.unprompted_bound(path)?;
        self.fetch_as(path, None, bound.as_ref())
    }

    /// `path`'s original is on this computer whole (downloaded, or waiting for its upload): listed for
    /// [`super::arrivals`], which gives the photo its content hash and its Smart Preview. No work here.
    pub fn note_arrival(&self, path: &str) {
        let mut a = lock(&self.arrivals);
        if !a.iter().any(|p| p == path) {
            a.push(path.to_string());
        }
    }

    /// Whether originals arrived that nobody has looked at yet (memory only).
    pub fn has_arrivals(&self) -> bool {
        !lock(&self.arrivals).is_empty()
    }

    /// The arrivals listed, taken off the list.
    pub fn take_arrivals(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.arrivals))
    }

    /// How many loads are downloading or waiting for `path`'s original now.
    #[cfg(test)]
    pub(crate) fn loads_waiting(&self, path: &str) -> usize {
        lock(&self.inflight).get(path).map_or(0, |g| Arc::strong_count(g) - 1)
    }

    /// [`Self::fetch`], counted under `label` (else `original:<extension>`), within `bound` when given.
    fn fetch_as(self: &Arc<Self>, path: &str, label: Option<&str>, bound: Option<&Bound>) -> Result<(PathBuf, Lease), String> {
        super::off_window_thread("a download")?;
        let l = Location::parse(path).ok_or_else(|| format!("{path}: not a bucket location"))?;
        let remote = self.remote(&l.reference)?;
        if !lightcraft_bucket::valid_key(&l.key) {
            return Err(format!("{}: {UNSAFE_KEY}", remote.reference.display(&l.key)));
        }
        let gate = Inflight::join(self, path);
        let _one = lock(&gate.gate.gate);
        if let Some(local) = self.local_file(path) {
            return Ok(local);
        }
        if gate.cancelled_meanwhile() {
            return Err(Failure::Cancelled.text(&remote.reference.display(&l.key)));
        }
        let shown = remote.reference.display(&l.key);
        let dest = lock(&self.cache).file_for(&l).ok_or("no folder for the bucket cache on this machine (bucket.cache sets one)")?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("bucket cache {}: {e}", parent.display()))?;
        }
        let task = self.activity.start("bucketDownload", "Downloading original", Cancel::Yes);
        task.set_unit(Unit::Bytes);
        task.detail(l.file_name());
        let cancel = task.cancel_flag().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let known = self.known(&remote, &l.key);
        let known_size = known.as_ref().map_or(0, |o| o.size);
        // hashed as it comes unless its SHA-256 is already known to be its content (the provider's always is): a
        // writer's word is checked the first time the whole original is downloaded anyway, never by a download of
        // its own
        let hash = !known.is_some_and(|o| o.sha256.is_some_and(|s| s.verified));
        lock(&self.downloads).insert(path.to_string(), (0, known_size));
        task.progress(0, known_size);
        let label = label.map_or_else(|| format!("original:{}", l.extension()), str::to_string);
        // (into a name of this process's own, then renamed: two processes fetching one original never share a file)
        let tmp = super::cache::temp_for(&dest);
        let opts =
            lightcraft_bucket::GetOptions { if_match: bound.and_then(|b| b.etag.as_deref()), max_bytes: bound.map(|b| b.max_bytes), sha256: hash };
        let got = self.labelled(&label, || {
            self.call(&remote, |c| {
                c.get_to_file(
                    &l.key,
                    &tmp,
                    &opts,
                    &mut |done, total| {
                        let total = total.unwrap_or(known_size);
                        task.progress(done, total);
                        lock(&self.downloads).insert(path.to_string(), (done, total));
                    },
                    &cancel,
                )
            })
        });
        lock(&self.downloads).remove(path);
        drop(task);
        let meta = match got {
            Ok(meta) => meta,
            Err(f) => {
                if matches!(f, Failure::Changed | Failure::Missing) {
                    // (a later download asks the bucket afresh)
                    self.forget(&remote, &l.key);
                }
                if matches!(f, Failure::Cancelled) {
                    // (said while the gate is still held: the loads waiting behind this download see it)
                    gate.gate.cancelled.fetch_add(1, Ordering::Release);
                }
                // (the client removes its partial file; a file at the destination is never half-written)
                return Err(f.text(&shown));
            }
        };
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{shown}: {}: {e}", dest.display()));
        }
        self.read_bytes.fetch_add(meta.size, Ordering::Relaxed);
        // (the whole original is here: its Smart Preview is made from it, by whoever drains the list)
        self.note_arrival(path);
        let mut info = self.said(&remote, &l.key, &meta);
        if let (Some(body), Some(said)) = (&meta.body_sha256, info.sha256.clone())
            && !said.verified
        {
            if said.value.eq_ignore_ascii_case(body) {
                info.sha256 = Some(Sha256Info { verified: true, ..said });
            } else {
                // the object isn't what its writer said: the claim is dropped for this version, and said so
                log::warn!("bucket: {shown}: {}", refuted_text(said.source));
                info.sha256 = None;
                info.sha256_warning = Some(refuted_text(said.source));
                info.sha256_refuted = Some(said.value);
            }
        }
        if let Some(body) = &meta.body_sha256
            && info.sha256.is_none()
            && info.sha256_refuted.is_none()
        {
            // the bucket says nothing of what it holds: the whole object was hashed as it came, so its SHA-256 is known
            // from here on, for this version (ETag) of it
            info.sha256 = Some(Sha256Info { value: body.to_ascii_lowercase(), source: Sha256Source::Download, verified: true });
        }
        self.learn(&remote, &l.key, info);
        self.flush_objects_if_due();
        // recorded and held in one step: no other download can evict it between the two
        let mut c = lock(&self.cache);
        c.insert(&l, meta.size, &meta.etag);
        c.lease(path);
        let file = c.touch(path);
        for gone in c.evict_to_limit(path) {
            log::info!("bucket cache: evicted {}", super::display_path(&remote_refs(&self.refs), &gone));
        }
        drop(c);
        self.save_cache();
        let lease = Lease { store: self.clone(), path: path.to_string() };
        file.map(|f| (f, lease)).ok_or_else(|| format!("{shown}: the downloaded original isn't in the cache"))
    }

    /// Open `path` for ranged reads: the cached file when there is one, else ranges of the object (see
    /// [`BucketRange`]). Errors carry the sentinels in their text.
    pub fn open_range(self: &Arc<Self>, path: &str) -> std::io::Result<Box<dyn RangeFile>> {
        self.open_range_counting(path, None)
    }

    fn open_range_counting(self: &Arc<Self>, path: &str, sink: Option<Arc<AtomicU64>>) -> std::io::Result<Box<dyn RangeFile>> {
        if let Some((file, lease)) = self.local_file(path) {
            let inner = crate::files::fs_range_opener()(&file.to_string_lossy())?;
            return Ok(Box::new(Leased { inner, _lease: lease }));
        }
        let io = |e: String| std::io::Error::other(e);
        if super::on_window_thread() {
            // (no request on the window's thread: a photo whose original isn't here is remote there)
            return Err(io(BUCKET_REMOTE.to_string()));
        }
        let l = Location::parse(path).ok_or_else(|| io(format!("{path}: not a bucket location")))?;
        let remote = self.remote(&l.reference).map_err(io)?;
        let info = self.object(&remote, &l).map_err(|f| io(f.text(&remote.reference.display(&l.key))))?;
        let background = !super::downloads_allowed();
        // (what another reader of this add read already)
        let spans = self.take_shared(path, &info.etag);
        let recalled = remote.unconfirmed(&l.key);
        Ok(Box::new(BucketRange {
            store: self.clone(),
            remote,
            path: path.to_string(),
            location: l,
            info,
            spans,
            fetched: 0,
            requests: 0,
            background,
            label: current_label(),
            local: None,
            sink,
            recalled,
        }))
    }

    /// Describe `path` from part of it, for an import: a HEIF from its boxes (`header`), a raw from the ranges its
    /// header readers need (`planned`, [`crate::files::planned_header_probe`]). `None` sends the import to the
    /// whole-file probe: another format, a raw the planner can't describe, a description that lacks the format, the
    /// size or both the capture time and the camera, or an original already cached (reading it whole is free).
    pub fn ranged_probe(self: &Arc<Self>, path: &str) -> Option<Result<ProbeInfo, String>> {
        // (read ahead of this import: not read again)
        if let Some(info) = lock(&self.probed).remove(path) {
            return Some(Ok(info));
        }
        self.ranged_probe_now(path)
    }

    /// Describe each of `paths` from part of it now ([`Self::ranged_probe`]), a few at once, and keep the descriptions
    /// for the import that follows (it takes each once; [`Self::forget_probed`] drops what it left). The paths that
    /// could not be described so and aren't on this computer: their import needs the whole original. Nothing is
    /// downloaded whole here (a small file, which a reader would otherwise fetch in one piece, is one of those).
    /// Second, the paths whose read failed (the bucket couldn't be reached), with why: nothing is known of them, so
    /// they are neither described nor counted in what a download would take, and the caller leaves them out of the
    /// import (its reader would otherwise fetch each whole once the bucket answers again, outside any total).
    /// `progress` is told how many are done.
    pub fn probe_ahead(
        self: &Arc<Self>,
        paths: &[String],
        cancel: &AtomicBool,
        progress: &(dyn Fn(usize) + Sync),
    ) -> (Vec<String>, Vec<(String, String)>) {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let done = std::sync::atomic::AtomicUsize::new(0);
        let whole: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());
        let failed: Mutex<Vec<(usize, String, String)>> = Mutex::new(Vec::new());
        std::thread::scope(|sc| {
            for _ in 0..PROBES_AHEAD.min(paths.len()) {
                sc.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = paths.get(i) else { break };
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        // (ranged reads only: a file its reader would rather download whole is one for the list)
                        match super::without_downloads(|| self.ranged_probe_now(path)) {
                            Some(Ok(info)) => {
                                lock(&self.probed).insert(path.clone(), info);
                            }
                            Some(Err(_)) if self.is_local(path) => {}
                            Some(Err(e)) => lock(&failed).push((i, path.clone(), e)),
                            None if self.is_local(path) => {}
                            None => lock(&whole).push((i, path.clone())),
                        }
                        progress(done.fetch_add(1, Ordering::Relaxed) + 1);
                    }
                });
            }
        });
        let mut whole = whole.into_inner().unwrap_or_else(PoisonError::into_inner);
        whole.sort();
        let mut failed = failed.into_inner().unwrap_or_else(PoisonError::into_inner);
        failed.sort();
        (whole.into_iter().map(|(_, p)| p).collect(), failed.into_iter().map(|(_, p, e)| (p, e)).collect())
    }

    /// Keep the bytes read of each of `paths` between its readers, until [`Self::release_shared`]: an add describes
    /// an object and then makes its thumbnail from the same header and preview, each through its own open file, and
    /// asks for no byte twice. At most [`SHARED_RANGES_MAX`] bytes are kept in all (past it a later reader asks
    /// again), and what an add left behind goes after [`SHARED_RANGES_AGE`].
    pub fn share_ranges(&self, paths: &[String]) {
        let mut shared = lock(&self.shared);
        shared.retain(|_, e| e.since.elapsed() < SHARED_RANGES_AGE);
        for p in paths {
            shared.entry(p.clone()).or_insert_with(|| SharedSpans { etag: String::new(), spans: Spans::default(), since: Instant::now() });
        }
    }

    /// Let go of the bytes kept for `paths` ([`Self::share_ranges`]).
    pub fn release_shared(&self, paths: &[String]) {
        let mut shared = lock(&self.shared);
        for p in paths {
            shared.remove(p);
        }
    }

    /// The bytes kept between readers now ([`Self::share_ranges`]).
    pub fn shared_range_bytes(&self) -> u64 {
        lock(&self.shared).values().map(SharedSpans::bytes).sum()
    }

    /// The bytes kept of `path` at version `etag`, for a reader that opens it (it gives them back when it closes).
    fn take_shared(&self, path: &str, etag: &str) -> Spans {
        let mut shared = lock(&self.shared);
        match shared.get_mut(path) {
            Some(e) if e.etag == etag => std::mem::take(&mut e.spans),
            // (another version's bytes are of no use to anyone now)
            Some(e) => {
                e.spans = Spans::default();
                Spans::default()
            }
            None => Spans::default(),
        }
    }

    /// A reader of `path` at version `etag` closes: its bytes are kept for the next one, while the path is shared and
    /// there is room.
    fn give_shared(&self, path: &str, etag: &str, spans: Spans) {
        if spans.is_empty() {
            return;
        }
        let mut shared = lock(&self.shared);
        let kept: u64 = shared.values().map(SharedSpans::bytes).sum();
        let Some(e) = shared.get_mut(path) else { return };
        if e.etag != etag {
            e.spans = Spans::default();
            e.etag = etag.to_string();
        }
        let mut room = SHARED_RANGES_MAX.saturating_sub(kept);
        e.spans.absorb(spans, &mut room);
    }

    /// Drop the descriptions [`Self::probe_ahead`] kept for `paths` that no import took.
    pub fn forget_probed(&self, paths: &[String]) {
        let mut probed = lock(&self.probed);
        for p in paths {
            probed.remove(p);
        }
    }

    fn ranged_probe_now(self: &Arc<Self>, path: &str) -> Option<Result<ProbeInfo, String>> {
        let described = self.ranged_probe_once(path);
        // (read with what this computer kept of an older version, replaced since: read again)
        if !matches!(described, Some(Ok(_))) && self.take_refreshed(path) {
            return self.ranged_probe_once(path);
        }
        described
    }

    fn ranged_probe_once(self: &Arc<Self>, path: &str) -> Option<Result<ProbeInfo, String>> {
        let l = Location::parse(path)?;
        if self.is_local(path) {
            return None;
        }
        let label = format!("probe:{}", l.extension());
        self.labelled(&label, || {
            let fetched = Arc::new(AtomicU64::new(0));
            let mut file = match self.open_range_counting(path, Some(fetched.clone())) {
                Ok(f) => f,
                Err(e) if e.to_string() == BUCKET_OFFLINE => return Some(Err(BUCKET_OFFLINE.to_string())),
                Err(e) if e.to_string() == BUCKET_NO_KEYS => return Some(Err(BUCKET_NO_KEYS.to_string())),
                Err(_) => return None,
            };
            let size = file.len();
            let (described, route) = if crate::files::is_heif_name(path) {
                let opener_file = std::sync::Mutex::new(Some(file));
                let opener: crate::media::RangeOpener = Arc::new(move |_: &str| {
                    lock(&opener_file).take().ok_or_else(|| std::io::Error::other("opened once")).map(|f| f as Box<dyn RangeFile>)
                });
                (crate::files::header_probe_over(opener)(path), "header")
            } else {
                (crate::files::planned_header_probe(&mut *file, path), "planned")
            };
            let info = match described {
                Some(Ok(info)) => info,
                Some(Err(e)) if e.contains(BUCKET_OFFLINE) => return Some(Err(BUCKET_OFFLINE.to_string())),
                _ => return None,
            };
            let complete =
                !info.format.is_empty() && info.width > 0 && info.height > 0 && (info.captured.is_some() || !info.meta.camera.trim().is_empty());
            if !complete {
                return None;
            }
            let bytes = fetched.load(Ordering::Relaxed);
            lock(&self.routes).insert(path.to_string(), ProbeRoute { route, bytes, size });
            let mut info = info;
            info.file_size = size;
            if info.file_modified.is_none() {
                info.file_modified = self.modified_of(path);
            }
            Some(Ok(info))
        })
    }

    /// Record that `path` was described by the whole-file probe, at the cost of `bytes` downloaded.
    pub(crate) fn note_whole_probe(&self, path: &str, bytes: u64, size: u64) {
        lock(&self.routes).insert(path.to_string(), ProbeRoute { route: "whole", bytes, size });
    }

    /// How `path` was described at its import (this session), if it was.
    pub fn probe_route(&self, path: &str) -> Option<ProbeRoute> {
        lock(&self.routes).get(path).cloned()
    }

    /// The object's modification time as the catalog stores file times (local civil time), when known.
    pub fn modified_of(&self, path: &str) -> Option<String> {
        let l = Location::parse(path)?;
        let remote = self.remote(&l.reference).ok()?;
        let t = self.known(&remote, &l.key)?.last_modified?;
        Some(crate::import::local_civil(t.timestamp()))
    }

    /// Where `path`'s original is now (see [`BucketState`]).
    pub fn state(&self, path: &str) -> BucketState {
        if let Some(&(done, total)) = lock(&self.downloads).get(path) {
            return BucketState::Downloading { done, total };
        }
        if let Some((done, total)) = lock(&self.uploads).as_ref().and_then(|q| q.progress(path)) {
            return BucketState::Uploading { done, total };
        }
        if self.pending.read().unwrap_or_else(PoisonError::into_inner).items.contains_key(path) {
            return BucketState::PendingUpload;
        }
        let cached = if lock(&self.cache).contains(path) { Some(lock(&self.cache).get(path).and_then(|e| e.pin)) } else { None };
        match cached {
            Some(Some(Pin::PendingUpload)) => BucketState::PendingUpload,
            Some(None) => BucketState::Local,
            None if self.pending.read().unwrap_or_else(PoisonError::into_inner).unreadable.is_some() => BucketState::Unknown,
            None => {
                let l = Location::parse(path);
                if l.as_ref().is_some_and(|l| self.without_keys(&l.reference).is_some()) {
                    return BucketState::NoKeys;
                }
                let down = l.and_then(|l| self.remote(&l.reference).ok()).is_some_and(|r| r.unreachable.load(Ordering::Relaxed));
                if down { BucketState::Unreachable } else { BucketState::Remote }
            }
        }
    }

    /// Remove `path`'s cached original (not a pinned one, nor one a load holds open): the bytes freed.
    pub fn evict(&self, path: &str) -> Option<u64> {
        let freed = lock(&self.cache).remove(path);
        if freed.is_some() {
            self.save_cache();
        }
        freed
    }

    /// The cached originals, by catalog path.
    pub fn cached_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.cache).entries().map(|(p, _)| p.clone()).collect();
        v.sort();
        v
    }

    pub fn cache_report(&self) -> CacheReport {
        let c = lock(&self.cache);
        let p = self.pending.read().unwrap_or_else(PoisonError::into_inner);
        CacheReport {
            dir: c.dir().map(|d| d.to_string_lossy().into_owned()),
            limit_bytes: c.limit(),
            used_bytes: c.used(),
            files: c.len(),
            pinned: c.entries().filter(|(_, e)| e.pin.is_some()).count() + p.items.len(),
            error: c.error().map(str::to_string),
            notice: c.notice().map(str::to_string),
            pending_dir: p.dir.as_ref().map(|d| d.dir().to_string_lossy().into_owned()),
            pending_files: p.items.len(),
            pending_bytes: p.items.values().map(|i| i.record.size).sum(),
            pending_missing: p.missing.len(),
            pending_orphans: p.orphans,
            pending_error: p.error.clone(),
            pending_unreadable: p.unreadable.clone(),
        }
    }

    /// Use `dir` as the folder of originals waiting for their upload (`None`: none on this computer; nothing can be
    /// imported with upload), and read what waits there. Originals an older version pinned in the cache are moved
    /// into it first (copied, recorded, and only then taken out of the cache).
    pub fn configure_pending(&self, dir: Option<PathBuf>) {
        self.configure_pending_in(dir, None);
    }

    /// [`Self::configure_pending`], keeping the folders made in `made` (see [`PendingDir::remembered_in`]).
    pub fn configure_pending_in(&self, dir: Option<PathBuf>, made: Option<PathBuf>) {
        {
            let mut p = self.pending.write().unwrap_or_else(PoisonError::into_inner);
            if p.dir.as_ref().map(|d| d.dir()) != dir.as_deref() {
                *p = PendingState::default();
                match dir.as_deref().map(|d| PendingDir::open(d).map(|o| o.remembered_in(made.clone()))) {
                    Some(Ok(d)) => p.dir = Some(d),
                    Some(Err(e)) => {
                        log::warn!("bucket pending: {e}");
                        p.error = Some(e);
                    }
                    None => p.error = Some("no folder on this computer for originals waiting for their upload".into()),
                }
            }
        }
        self.migrate_legacy_pins();
        self.rescan_pending();
    }

    /// Read again what waits in the folder (another process may have added or finished some).
    /// A folder that can't be read (a drive gone, no permission) keeps what was read before, and says so
    /// ([`Self::pending_unreadable`]): never "nothing waits".
    pub fn rescan_pending(&self) {
        let Some(dir) = self.pending_dir() else { return };
        dir.settle_crashed_claims();
        match dir.scan() {
            Ok(scan) => {
                let mut p = self.pending.write().unwrap_or_else(PoisonError::into_inner);
                p.items = scan.items.into_iter().map(|i| (i.record.path(), i)).collect();
                p.missing = scan.missing;
                p.orphans = scan.orphans;
                p.unreadable = None;
            }
            Err(e) => {
                log::warn!("bucket pending: the folder of originals waiting to upload can't be read: {e}");
                self.pending.write().unwrap_or_else(PoisonError::into_inner).unreadable = Some(e);
            }
        }
    }

    /// Why the folder of originals waiting for their upload can't be read now, when it can't.
    pub fn pending_unreadable(&self) -> Option<String> {
        self.pending.read().unwrap_or_else(PoisonError::into_inner).unreadable.clone()
    }

    /// The folder of originals waiting for their upload, when one is in use.
    pub fn pending_dir(&self) -> Option<PendingDir> {
        self.pending.read().unwrap_or_else(PoisonError::into_inner).dir.clone()
    }

    /// Why there is no folder of originals waiting for upload, when there isn't.
    pub fn pending_error(&self) -> Option<String> {
        self.pending.read().unwrap_or_else(PoisonError::into_inner).error.clone()
    }

    /// The original waiting at `path`, as last read.
    pub fn pending_item(&self, path: &str) -> Option<Item> {
        self.pending.read().unwrap_or_else(PoisonError::into_inner).items.get(path).cloned()
    }

    /// Every original waiting for its upload, as last read (and those whose file is gone).
    pub fn pending_items(&self) -> (Vec<Item>, Vec<Item>) {
        let p = self.pending.read().unwrap_or_else(PoisonError::into_inner);
        let mut v: Vec<Item> = p.items.values().cloned().collect();
        v.sort_by_key(|i| i.record.path());
        (v, p.missing.clone())
    }

    /// The catalog paths of the originals waiting for their upload.
    pub fn pending_uploads(&self) -> Vec<String> {
        self.pending_items().0.iter().map(|i| i.record.path()).collect()
    }

    /// Copy the local file `src` in as an original waiting for its upload to reference `r`'s bucket at `destination`
    /// (its key from the SHA-256 of the bytes copied), with its record. `created: false` when that original was
    /// waiting already.
    pub fn stage_pending(
        &self,
        src: &Path,
        r: &BucketRef,
        destination: &Destination,
        library: &str,
        claim: &Claim,
        cancel: &AtomicBool,
    ) -> Result<Staged, String> {
        let dir = self.pending_dir().ok_or_else(|| self.pending_error().unwrap_or_else(|| "no folder for originals waiting for upload".into()))?;
        let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let record = Record {
            reference: r.id.clone(),
            destination: Some(destination.clone()),
            read_profile: Some(r.read_profile.clone()),
            write_profile: r.write_profile.clone(),
            name: name.clone(),
            library: library.to_string(),
            ..Record::default()
        };
        let staged = dir.stage(src, record, |sha| lightcraft_bucket_upload::object_key(&r.prefix, sha, &name), claim, cancel, None)?;
        self.pending.write().unwrap_or_else(PoisonError::into_inner).items.insert(staged.item.record.path(), staged.item.clone());
        Ok(staged)
    }

    /// The claims of an import that stages originals ([`PendingDir::claim`]).
    pub fn claim_pending(&self) -> Result<Claim, String> {
        self.pending_dir().ok_or_else(|| self.pending_error().unwrap_or_else(|| "no folder for originals waiting for upload".into()))?.claim()
    }

    /// An import doesn't keep `item` (see [`PendingDir::take_back`]).
    pub fn take_back_pending(&self, item: &Item, claim: &Claim) {
        if let Some(dir) = self.pending_dir()
            && dir.take_back(item, claim)
        {
            self.pending.write().unwrap_or_else(PoisonError::into_inner).items.remove(&item.record.path());
        }
    }

    /// An import keeps `item` (see [`PendingDir::keep`]).
    pub fn keep_pending(&self, item: &Item, claim: &Claim, batch: &str, captured: Option<String>) -> Option<Kept> {
        let kept = self.pending_dir()?.keep(item, claim, batch, captured);
        let mut p = self.pending.write().unwrap_or_else(PoisonError::into_inner);
        match &kept {
            Kept::Waiting(i) => {
                p.items.insert(i.record.path(), (**i).clone());
            }
            Kept::InBucket => {
                p.items.remove(&item.record.path());
            }
        }
        Some(kept)
    }

    /// Hold the original `item` for its upload: `None` while another process (or worker) has it.
    pub fn lock_pending(&self, item: &Item) -> Result<Option<ItemLock>, String> {
        self.pending_dir().ok_or("no folder for originals waiting for upload")?.lock(&item.id)
    }

    /// `item`'s upload was verified (its object has `size` and `etag`): its file goes into the cache of originals as an
    /// ordinary, evictable download (or is deleted when the cache can't take it, or when it isn't `intact`: no
    /// longer the content that is in the bucket), then its record is removed.
    pub fn finish_pending(&self, item: &Item, held: ItemLock, size: u64, etag: &str, sha256: Option<Sha256Info>, intact: bool) -> Result<(), String> {
        let dir = self.pending_dir().ok_or("no folder for originals waiting for upload")?;
        let path = item.record.path();
        let l = Location::new(&item.record.reference, &item.record.key);
        let dest = lock(&self.cache).file_for(&l).filter(|_| intact);
        dir.finish(item, held, |file| {
            let Some(dest) = &dest else { return };
            // copied (or moved) without the cache's lock: the grid reads it every frame
            match super::cache::place_file(file, dest, true) {
                Ok(n) => {
                    let mut c = lock(&self.cache);
                    c.insert(&l, n, etag);
                    for gone in c.evict_to_limit(&path) {
                        log::info!("bucket cache: evicted {}", super::display_path(&remote_refs(&self.refs), &gone));
                    }
                    drop(c);
                    self.save_cache();
                }
                Err(e) => log::warn!("bucket cache: the uploaded original {} isn't kept: {e}", self.display(&path)),
            }
        })?;
        self.pending.write().unwrap_or_else(PoisonError::into_inner).items.remove(&path);
        if let Ok(remote) = self.remote(&l.reference) {
            self.learn(&remote, &l.key, ObjectInfo { size, etag: etag.to_string(), sha256, ..ObjectInfo::default() });
        }
        Ok(())
    }

    /// Record where the waiting originals of reference `id` that have no bucket recorded go (a person confirmed it):
    /// how many. One recorded is never changed.
    pub fn confirm_pending(&self, id: &str, destination: &Destination) -> usize {
        let Some(dir) = self.pending_dir() else { return 0 };
        let mut n = 0;
        for item in self.pending_items().0 {
            if item.record.reference != id || item.record.destination.is_some() {
                continue;
            }
            let Ok(Some(held)) = dir.lock(&item.id) else { continue };
            let record = Record { destination: Some(destination.clone()), ..item.record.clone() };
            // the copy under its new name and record first; the old ones go only once those are in place
            if dir.adopt(&item.file, record).is_ok() {
                let _ = dir.finish(&item, held, |_| {});
                n += 1;
            }
        }
        self.rescan_pending();
        n
    }

    /// Move originals an older version pinned in the cache into the folder of originals waiting for upload: each is
    /// copied there with its record (from the pin and, when there, the old `uploads.json`), and only then unpinned and
    /// removed from the cache. Without that folder they stay pinned (never evicted).
    fn migrate_legacy_pins(&self) {
        let Some(dir) = self.pending_dir() else { return };
        let (pins, cache_dir, unkeyed) = {
            let c = lock(&self.cache);
            (c.legacy_pins(), c.dir().map(Path::to_path_buf), c.unkeyed_files())
        };
        let Some(cache_dir) = cache_dir else { return };
        let legacy: HashMap<String, Value> = std::fs::read(cache_dir.join("uploads.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v.get("jobs").and_then(Value::as_object).map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect()))
            .unwrap_or_default();
        let text = |path: &str, k: &str| legacy.get(path).and_then(|v| v.get(k)).and_then(Value::as_str).map(str::to_string);
        let record_of = |path: &str, l: &Location, destination: Option<Destination>| Record {
            reference: l.reference.clone(),
            key: l.key.clone(),
            destination,
            name: text(path, "name").unwrap_or_else(|| l.file_name().to_string()),
            captured: text(path, "captured"),
            sha256: text(path, "sha256").unwrap_or_default(),
            ..Record::default()
        };
        let mut moved = false;
        for (path, entry) in pins {
            let l = Location::new(&entry.reference, &entry.key);
            let Some(src) = lock(&self.cache).file_for(&l) else { continue };
            match dir.adopt(&src, record_of(&path, &l, entry.destination.clone())) {
                Ok(_) => {
                    let mut c = lock(&self.cache);
                    c.clear_pin(&path);
                    let _ = c.remove(&path);
                    moved = true;
                    log::info!("bucket: {} moved to the folder of originals waiting for upload", l.to_path());
                }
                Err(e) => log::warn!("bucket: {} stays pinned in the cache: {e}", l.to_path()),
            }
        }
        // an index that didn't read: the old queue's file still names what was waiting
        for path in legacy.keys() {
            let Some(l) = Location::parse(path) else { continue };
            let Some(src) = lock(&self.cache).file_for(&l).filter(|f| unkeyed.contains(f)) else { continue };
            if dir.adopt(&src, record_of(path, &l, None)).is_ok() {
                let mut c = lock(&self.cache);
                c.touch(path);
                let _ = c.remove(path);
                moved = true;
            }
        }
        if moved {
            self.save_cache();
        }
    }

    /// The bucket reference `r` stands for, as this computer's credentials resolve its read profile (the one the
    /// person browses and connected with), without a request. When its write profile resolves too, it must be the same
    /// bucket: an error otherwise.
    pub fn destination_for(&self, r: &BucketRef) -> Result<Destination, String> {
        let read = self.reader(&r.id)?.destination().map_err(|e| sanitize(&e.to_string()))?;
        if let Ok(w) = self.write_client(r) {
            let write = w.destination().map_err(|e| sanitize(&e.to_string()))?;
            if write != read {
                return Err(format!("bucket reference '{}': its write profile is {write}, its read profile {read}", r.id));
            }
        }
        Ok(read)
    }

    /// Where an import into reference `r` uploads, checked now without a request: its write profile must resolve on
    /// this computer, to the bucket its read profile resolves to. An import that couldn't upload is refused up front
    /// (it would only keep its originals here, waiting).
    pub fn upload_destination(&self, r: &BucketRef) -> Result<Destination, String> {
        let read = self.reader(&r.id)?.destination().map_err(|e| sanitize(&e.to_string()))?;
        let w = self.write_client(r).map_err(|e| format!("bucket reference '{}' can't upload from this computer: {e}", r.id))?;
        let write = w.destination().map_err(|e| sanitize(&e.to_string()))?;
        if write != read {
            return Err(format!(
                "bucket reference '{}' can't upload from this computer: its write profile is {write}, its read profile {read} (fix the credentials file)",
                r.id
            ));
        }
        Ok(read)
    }

    /// The reference `id` in use, when there is one.
    pub fn reference(&self, id: &str) -> Option<BucketRef> {
        self.remote(id).ok().map(|r| r.reference.clone())
    }

    /// The read client of reference `id` (the one loads use), made now when there is none yet.
    pub fn reader(&self, id: &str) -> Result<Arc<dyn ObjectStore>, String> {
        let remote = self.remote(id)?;
        let mut c = lock(&remote.client);
        if let Some(c) = c.as_ref() {
            return Ok(c.clone());
        }
        let connector = self.connector.read().unwrap_or_else(PoisonError::into_inner).clone();
        let made = connector(&remote.reference, &self.counters).map_err(|e| sanitize(&e))?;
        *c = Some(made.clone());
        Ok(made)
    }

    /// A client for `r` as its read profile names it (not one of the references in use: an upload's own reference, as
    /// its record says). No request is made.
    pub fn client_for(&self, r: &BucketRef) -> Result<Arc<dyn ObjectStore>, String> {
        // (made to send requests: never on the window's thread)
        super::off_window_thread("a client for requests")?;
        let connector = self.connector.read().unwrap_or_else(PoisonError::into_inner).clone();
        connector(r, &self.counters).map_err(|e| sanitize(&e))
    }

    /// A client signing with `r`'s write profile (checked against the reference as the read profile is), counting
    /// into the same counters. An error when the reference has none or this computer's credentials file lacks it.
    pub fn writer(&self, r: &BucketRef) -> Result<Arc<dyn ObjectStore>, String> {
        super::off_window_thread("a client for uploads")?;
        self.write_client(r)
    }

    /// [`Self::writer`] for its destination alone (no request is made with it): on any thread.
    fn write_client(&self, r: &BucketRef) -> Result<Arc<dyn ObjectStore>, String> {
        let w =
            r.write_profile.as_deref().filter(|w| !w.trim().is_empty()).ok_or_else(|| format!("bucket reference '{}' has no write profile", r.id))?;
        let as_writer = BucketRef { read_profile: w.to_string(), ..r.clone() };
        let connector = self.connector.read().unwrap_or_else(PoisonError::into_inner).clone();
        connector(&as_writer, &self.counters).map_err(|e| sanitize(&e))
    }

    /// The cache folder in use on this machine.
    pub fn cache_dir(&self) -> Option<PathBuf> {
        lock(&self.cache).dir().map(Path::to_path_buf)
    }

    /// Register the uploader's queue: it is handed [`Self::pending_uploads`] at once (uploads resume after a restart).
    pub fn register_upload_queue(&self, queue: Arc<dyn UploadQueue>) {
        queue.resume(self.pending_uploads());
        *lock(&self.uploads) = Some(queue);
    }

    /// Counters for `bucket.stats`: the client's (requests, bytes, wall time per operation and label; empty for a
    /// fake store) and the ranged reads' (bytes fetched against the objects' sizes per label).
    pub fn stats(&self, reset: bool) -> (lightcraft_bucket::Snapshot, BTreeMap<String, RangedTally>) {
        let snap = if reset { self.counters.take() } else { self.counters.snapshot() };
        let ranged = if reset { std::mem::take(&mut *lock(&self.ranged)) } else { lock(&self.ranged).clone() };
        (snap, ranged)
    }

    fn get_range(&self, remote: &Remote, l: &Location, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Failure> {
        let _turn = remote.range_slot();
        let r =
            self.call(remote, |c| if etag.is_empty() { c.get_range(&l.key, offset, len) } else { c.get_range_if_match(&l.key, etag, offset, len) });
        if matches!(r, Err(Failure::Changed) | Err(Failure::Missing)) {
            // a later open asks the bucket afresh
            self.forget(remote, &l.key);
        } else if let Ok(data) = &r {
            remote.confirm(&l.key);
            self.read_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        r
    }
}

fn remote_refs(refs: &RwLock<HashMap<String, Arc<Remote>>>) -> Vec<BucketRef> {
    refs.read().unwrap_or_else(PoisonError::into_inner).values().map(|r| r.reference.clone()).collect()
}

/// A cached original opened for ranged reads, held in the cache while open.
struct Leased {
    inner: Box<dyn RangeFile>,
    _lease: Lease,
}

impl RangeFile for Leased {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.inner.read_at(offset, buf)
    }
}

/// An object not in the cache, read in ranges, each fetched with `If-Match` on the ETag the object was opened with (an
/// object replaced meanwhile fails the read rather than mixing two versions). What is fetched is kept for the life of
/// the open file, so no byte is asked for twice.
///
/// The ranges a caller announces ([`RangeFile::prefetch`]) are fetched as they are, those at most
/// [`RANGE_MERGE_GAP`] apart in one request, several requests at once. A read that was not announced fetches what it
/// lacks, and at least [`READ_AHEAD`] from there.
///
/// In the background the reads may fetch at most [`BACKGROUND_SHARE_PCT`] of the object. On an interactive thread a
/// single read of half the object or more downloads the original into the cache instead and reads that.
struct BucketRange {
    store: Arc<BucketStore>,
    remote: Arc<Remote>,
    path: String,
    location: Location,
    info: ObjectInfo,
    spans: Spans,
    fetched: u64,
    requests: u64,
    background: bool,
    label: String,
    local: Option<Box<dyn RangeFile>>,
    sink: Option<Arc<AtomicU64>>,
    /// What is known of the object is from this computer's object index, and no request has confirmed it yet.
    recalled: bool,
}

impl BucketRange {
    /// The first request for an object known only from this computer's object index found another version in the
    /// bucket: what was kept is dropped (by the request), and the bucket is asked what the object is now. `true` when
    /// it is the same size, so this reader goes on with the new version; else the reader, which was told the old
    /// size, fails, and whoever asked reads again ([`BucketStore::take_refreshed`]).
    fn refresh(&mut self) -> bool {
        let Ok(now) = self.store.object(&self.remote, &self.location) else { return false };
        self.recalled = false;
        if now.size == self.info.size {
            self.info = now;
            return true;
        }
        lock(&self.store.refreshed).insert(self.path.clone());
        false
    }

    /// Whether fetching `more` bytes would take a background reader past its share of the object.
    fn past_share(&self, more: u64) -> bool {
        self.background && self.fetched.saturating_add(more).saturating_mul(100) > self.info.size.saturating_mul(BACKGROUND_SHARE_PCT)
    }

    /// Whether a read of `len` bytes is one an interactive thread downloads the whole original for.
    fn wants_whole(&self, len: u64) -> bool {
        !self.background && len.saturating_mul(2) >= self.info.size
    }

    /// Fetch `pieces` (ranges `start..end` in order, apart, none held), one request each, and hold them. The first
    /// request for an object not confirmed yet goes alone (it may find the object changed, [`Self::refresh`]); the
    /// rest run [`ROUND_THREADS`] at once. What arrived is held and counted even when another piece failed; the error
    /// is that of the first piece that did.
    fn fetch(&mut self, pieces: &[(u64, u64)]) -> std::io::Result<()> {
        let total: u64 = pieces.iter().map(|(s, e)| e - s).sum();
        if self.past_share(total) {
            return Err(std::io::Error::other(BUCKET_REMOTE));
        }
        let mut rest = pieces;
        if let Some((&(start, end), more)) = pieces.split_first()
            && (self.recalled || more.is_empty())
        {
            let len = end - start;
            let mut got = self.store.get_range(&self.remote, &self.location, &self.info.etag, start, len);
            if matches!(got, Err(Failure::Changed)) && self.recalled && self.spans.is_empty() && self.refresh() {
                got = self.store.get_range(&self.remote, &self.location, &self.info.etag, start, len);
            }
            self.recalled = false;
            self.hold(start, len, got)?;
            rest = more;
        }
        if rest.is_empty() {
            return Ok(());
        }
        let results: Vec<Mutex<Option<Result<Vec<u8>, Failure>>>> = rest.iter().map(|_| Mutex::new(None)).collect();
        {
            let (store, remote, location, etag) = (&self.store, &self.remote, &self.location, self.info.etag.as_str());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let work = || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let (Some(&(start, end)), Some(slot)) = (rest.get(i), results.get(i)) else { break };
                    if failed.load(Ordering::Relaxed) {
                        break;
                    }
                    let got = store.get_range(remote, location, etag, start, end - start);
                    if got.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    *lock(slot) = Some(got);
                }
            };
            // (the other threads' requests are counted under this thread's label)
            let label = LABEL.with(|l| l.borrow().clone());
            std::thread::scope(|sc| {
                for _ in 1..ROUND_THREADS.min(rest.len()) {
                    sc.spawn(|| match &label {
                        Some(label) => store.labelled(label, work),
                        None => work(),
                    });
                }
                work();
            });
        }
        let mut first_error = None;
        for (&(start, end), slot) in rest.iter().zip(results) {
            let Some(got) = slot.into_inner().unwrap_or_else(PoisonError::into_inner) else { continue };
            if let Err(e) = self.hold(start, end - start, got) {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Hold and count what a request for `len` bytes from `start` answered, or word its failure.
    fn hold(&mut self, start: u64, len: u64, got: Result<Vec<u8>, Failure>) -> std::io::Result<()> {
        let data = got.map_err(|f| std::io::Error::other(f.text(&self.remote.reference.display(&self.location.key))))?;
        if data.len() as u64 != len {
            return Err(std::io::Error::other(format!("{}: short range ({} of {len} bytes)", self.path, data.len())));
        }
        self.requests += 1;
        self.fetched += len;
        if let Some(s) = &self.sink {
            s.fetch_add(len, Ordering::Relaxed);
        }
        self.spans.insert(start, data);
        Ok(())
    }
}

impl RangeFile for BucketRange {
    fn len(&self) -> u64 {
        self.info.size
    }

    fn prefetch(&mut self, ranges: &[(u64, u64)]) -> std::io::Result<()> {
        // (a cached file reads itself; a range the read downloads the whole original for is left to that read, and
        // so is the rest of its round: they are read from the download)
        if self.local.is_some() || ranges.iter().any(|(s, e)| self.wants_whole(e.saturating_sub(*s))) {
            return Ok(());
        }
        let lacking: Vec<(u64, u64)> = union(ranges, self.info.size).into_iter().flat_map(|(s, e)| self.spans.missing(s, e)).collect();
        if lacking.is_empty() {
            return Ok(());
        }
        self.fetch(&joined(lacking, RANGE_MERGE_GAP))
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        if let Some(local) = self.local.as_mut() {
            return local.read_at(offset, buf);
        }
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|e| *e <= self.info.size)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))?;
        if self.wants_whole(buf.len() as u64) {
            // most of the object at once: the original, downloaded into the cache (with its activity row)
            let (file, lease) = self.store.fetch(&self.path).map_err(std::io::Error::other)?;
            let inner = crate::files::fs_range_opener()(&file.to_string_lossy())?;
            let mut local: Box<dyn RangeFile> = Box::new(Leased { inner, _lease: lease });
            let r = local.read_at(offset, buf);
            self.local = Some(local);
            return r;
        }
        let mut pieces = joined(self.spans.missing(offset, end), RANGE_MERGE_GAP);
        if !pieces.is_empty() {
            let exact = pieces.clone();
            // (nobody said what comes next: more is asked for than a small read lacks, up to what is held already)
            if let Some(last) = pieces.last_mut()
                && last.1 == end
            {
                let stop = self.spans.next_start(end).unwrap_or(self.info.size).min(self.info.size);
                last.1 = end.max(last.0.saturating_add(READ_AHEAD).min(stop));
            }
            // (in the background, when the extra would take the reads past their share, only what is lacking)
            let ahead: u64 = pieces.iter().map(|(s, e)| e - s).sum();
            self.fetch(if self.past_share(ahead) { &exact } else { &pieces })?;
        }
        if self.spans.read(offset, buf) { Ok(()) } else { Err(std::io::Error::other("range missing")) }
    }

    fn modified(&self) -> Option<String> {
        self.info.last_modified.map(|t| crate::import::local_civil(t.timestamp()))
    }
}

impl Drop for BucketRange {
    fn drop(&mut self) {
        self.store.give_shared(&self.path, &self.info.etag, std::mem::take(&mut self.spans));
        let mut ranged = lock(&self.store.ranged);
        let t = ranged.entry(self.label.clone()).or_default();
        t.opens += 1;
        t.requests += self.requests;
        t.bytes_fetched += self.fetched;
        t.object_bytes += self.info.size;
    }
}

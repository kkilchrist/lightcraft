//! Originals in a bucket: photos whose original is an object in a user-owned S3-compatible bucket (AWS S3,
//! Cloudflare R2, Backblaze B2) while the catalog, edits, thumbnails and smart previews stay local
//! (`docs/bucket-originals.md`).
//!
//! - [`location`]: the catalog path of such a photo, `bucket://<reference>/<key>`, and the bucket references a
//!   library keeps in `prefs.json`. Builds everywhere.
//! - `store` (native): the object index, the local cache of originals, reachability, downloads with progress and
//!   cancel, ranged reads ([`crate::media::RangeFile`]) and the ranged header probe.
//! - `hooks` (native): [`crate::Session::with_bucket`] wraps each file hook so a bucket path goes to the store and
//!   anything else to the hook installed before.
//!
//! The rule the hooks keep: background work ([`crate::memory::is_background`], or [`without_downloads`]) never
//! downloads a whole original. It reads ranges (embedded previews, a HEIF's thumbnail, headers) or answers
//! [`BUCKET_REMOTE`]; an interactive load downloads into the cache, with a row on the activity stack.

pub mod location;

pub use location::{BucketRef, Location, SCHEME, display_path, is_bucket_path, valid_prefix, valid_ref_id};

pub use crate::media::{BUCKET_CANCELLED, BUCKET_CONFIRM, BUCKET_NO_KEYS, BUCKET_OFFLINE, BUCKET_REMOTE};

#[cfg(not(target_arch = "wasm32"))]
pub mod approvals;
#[cfg(not(target_arch = "wasm32"))]
pub mod arrivals;
#[cfg(not(target_arch = "wasm32"))]
mod cache;
#[cfg(not(target_arch = "wasm32"))]
mod hooks;
#[cfg(not(target_arch = "wasm32"))]
pub mod machine;
#[cfg(not(target_arch = "wasm32"))]
mod object_store;
#[cfg(not(target_arch = "wasm32"))]
mod objects;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod owner;
#[cfg(not(target_arch = "wasm32"))]
pub mod pending;
#[cfg(not(target_arch = "wasm32"))]
mod spans;
#[cfg(not(target_arch = "wasm32"))]
mod store;
#[cfg(not(target_arch = "wasm32"))]
mod thumbs;
#[cfg(not(target_arch = "wasm32"))]
mod uploads;

/// `bucket.import` in steps, for a window that reads the files off its UI thread.
#[cfg(not(target_arch = "wasm32"))]
pub use crate::cmd::bucket::{
    BucketAdd, BucketFetch, BucketList, UploadImport, answer_ids, connect_check, download_need_of, import_waited, keep_thumbnails,
};
#[cfg(not(target_arch = "wasm32"))]
pub use cache::{Destination, Pin};
/// What a form that takes credentials from a person builds a profile with (`lightcraft-bucket`'s own).
#[cfg(not(target_arch = "wasm32"))]
pub use lightcraft_bucket::{
    AddressingStyle, Credentials, Profile, Provider, Secret, b2_endpoint, check_profile, r2_endpoint, typed_endpoint, valid_bucket_name,
};
#[cfg(not(target_arch = "wasm32"))]
pub use object_store::{
    CREDENTIALS_ENV, Connector, NoKeys, ObjectStore, ProfileConnector, check_against_profile, connector_with_file, credentials_path,
    default_connector, default_profile_connector, missing_keys, profile_matches,
};
#[cfg(not(target_arch = "wasm32"))]
pub use store::{
    BucketState, BucketStore, CacheReport, DownloadNeed, DownloadsAllowed, KeysMissing, Lease, MAX_UNPROMPTED_DOWNLOAD_PER_FILE,
    MAX_UNPROMPTED_DOWNLOAD_PER_FOLDER, OFFLINE_BACKOFF, ObjectInfo, ProbeRoute, RangedTally, Sha256Info, UploadQueue,
};
#[cfg(not(target_arch = "wasm32"))]
pub use thumbs::{KeepThumbnails, merge_thumbnails};
#[cfg(not(target_arch = "wasm32"))]
pub use uploads::{BatchReport, JobState, PARALLEL as UPLOAD_PARALLEL, Uploads};

#[cfg(any(test, feature = "test-support"))]
#[cfg(not(target_arch = "wasm32"))]
pub mod fake;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests_upload;

thread_local! {
    static NO_DOWNLOADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static GRID_THUMBNAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WINDOW_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Requests this thread tried to make as the window's, refused ([`set_window_thread`]).
    static WINDOW_VIOLATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Mark this thread as the window's (the app's frame loop, a headless window harness): no bucket request may run on
/// it. One that tries is refused ([`BUCKET_ON_WINDOW_THREAD`]) and counted ([`window_violations`]).
pub fn set_window_thread(on: bool) {
    WINDOW_THREAD.with(|b| b.set(on));
}

/// Whether this thread is the window's ([`set_window_thread`]).
pub fn on_window_thread() -> bool {
    WINDOW_THREAD.with(|b| b.get())
}

/// How many bucket requests this thread tried to make while it was the window's (each refused). Asked on the window's
/// thread: its own count (a test's window is its own thread, so tests running at once don't mix theirs).
pub fn window_violations() -> usize {
    WINDOW_VIOLATIONS.with(std::cell::Cell::get)
}

/// The refusal of a bucket request on the window's thread (a defect: it is logged and counted).
pub const BUCKET_ON_WINDOW_THREAD: &str = "a bucket request can't run on the window's thread";

/// `Err` (counted, logged) when this thread is the window's: a bucket request must not run here.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn off_window_thread(what: &str) -> Result<(), String> {
    if !on_window_thread() {
        return Ok(());
    }
    WINDOW_VIOLATIONS.with(|n| n.set(n.get() + 1));
    log::error!("bucket: {what} on the window's thread, refused");
    Err(BUCKET_ON_WINDOW_THREAD.to_string())
}

/// Run `f` as a grid thumbnail's job: the one kind of background work that may download an original whole
/// ([`BucketStore::thumbnail_original`]), when it is no larger than this computer allows without asking.
pub fn for_grid_thumbnail<R>(f: impl FnOnce() -> R) -> R {
    let was = GRID_THUMBNAIL.with(|b| b.replace(true));
    let r = f();
    GRID_THUMBNAIL.with(|b| b.set(was));
    r
}

/// Run `f` with whole-original downloads refused on this thread, as in [`crate::memory::in_background`] but without
/// its memory-gate meaning: for automatic work that loads sources on threads of its own (the background
/// preparation's builds, the smart-preview look refresh, the AI denoise queue, the face scan).
pub fn without_downloads<R>(f: impl FnOnce() -> R) -> R {
    let was = NO_DOWNLOADS.with(|b| b.replace(true));
    let r = f();
    NO_DOWNLOADS.with(|b| b.set(was));
    r
}

/// The environment variable that sets the cache of originals' folder on this machine.
pub const CACHE_DIR_ENV: &str = "LIGHTCRAFT_BUCKET_CACHE_DIR";

/// The folder of the cache of originals on this machine: `$LIGHTCRAFT_BUCKET_CACHE_DIR` (absolute), else
/// `bucket-originals` in the machine's cache folder ([`crate::config::cache_dir`]). A per-machine setting, never a
/// library's.
pub fn cache_root() -> Option<std::path::PathBuf> {
    match std::env::var_os(CACHE_DIR_ENV).map(std::path::PathBuf::from).filter(|p| p.is_absolute()) {
        Some(p) => Some(p),
        None => crate::config::cache_dir().map(|d| d.join("bucket-originals")),
    }
}

/// Whether this thread may download a whole original: not in the background ([`crate::memory::is_background`]), not
/// inside [`without_downloads`], and not the window's thread ([`set_window_thread`]: there a photo whose original
/// isn't here is [`BUCKET_REMOTE`], and the caller downloads it on a worker first).
pub fn downloads_allowed() -> bool {
    !crate::memory::is_background() && !NO_DOWNLOADS.with(|b| b.get()) && !on_window_thread()
}

/// Whether this thread may download an original whole for a thumbnail ([`BucketStore::thumbnail_original`]):
/// only in a grid thumbnail's job ([`for_grid_thumbnail`]), never in automatic work run [`without_downloads`] (the
/// background preparation, the face scan) nor elsewhere in the background (Find Similar, the loupe's look-ahead), which
/// would otherwise download every such original of a library.
pub fn thumbnail_downloads_allowed() -> bool {
    GRID_THUMBNAIL.with(|b| b.get()) && !NO_DOWNLOADS.with(|b| b.get()) && !on_window_thread()
}

/// Why an action's whole downloads are asked about first: which of this computer's two limits they are over, or
/// that they can't be measured against them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadLimit {
    /// One original is larger than the largest downloaded whole without asking
    /// (`MAX_UNPROMPTED_DOWNLOAD_PER_FILE`, `bucket.cache {maxUnpromptedDownloadPerFileMb}`).
    PerFile,
    /// The action's originals add up to more than one action of several files downloads without asking
    /// (`MAX_UNPROMPTED_DOWNLOAD_PER_FOLDER`, `bucket.cache {maxUnpromptedDownloadPerFolderMb}`).
    PerFolder,
    /// Under both limits as far as is known, but the size of at least one original isn't known on this computer
    /// (not in its object index, not in the catalog): what the action downloads can't be bounded, so it asks.
    UnknownSize,
}

impl DownloadLimit {
    /// `perFile`, `perFolder` or `unknownSize`, as results and refusals name it.
    pub fn name(self) -> &'static str {
        match self {
            DownloadLimit::PerFile => "perFile",
            DownloadLimit::PerFolder => "perFolder",
            DownloadLimit::UnknownSize => "unknownSize",
        }
    }

    fn named(name: &str) -> Option<DownloadLimit> {
        [DownloadLimit::PerFile, DownloadLimit::PerFolder, DownloadLimit::UnknownSize].into_iter().find(|l| l.name() == name)
    }
}

/// What an action that was refused would download whole, and why it asks: the structured form of a
/// [`BUCKET_CONFIRM`] refusal ([`crate::ErrorKind::ConfirmDownloads`]). Frontends decide on this, not on words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmNeed {
    /// How many originals.
    pub files: usize,
    /// Their bytes, as far as known: at least this many when `unknown` isn't 0.
    pub bytes: u64,
    /// How many of them have no known size.
    #[serde(default)]
    pub unknown: usize,
    pub limit: DownloadLimit,
}

impl ConfirmNeed {
    /// The refusal's text: [`BUCKET_CONFIRM`], the numbers and the limit's name
    /// (`… (3 originals, 1288490188 bytes, limit perFolder)`; with sizes that aren't known
    /// `… (3 originals, at least 1288490188 bytes, 2 of unknown size, limit unknownSize)`).
    pub fn text(&self) -> String {
        let s = if self.files == 1 { "" } else { "s" };
        let (files, bytes, limit) = (self.files, self.bytes, self.limit.name());
        match self.unknown {
            0 => format!("{BUCKET_CONFIRM} ({files} original{s}, {bytes} bytes, limit {limit})"),
            unknown => format!("{BUCKET_CONFIRM} ({files} original{s}, at least {bytes} bytes, {unknown} of unknown size, limit {limit})"),
        }
    }

    /// The need `text` is, when the whole of it is exactly a refusal's text. One that only contains such a text (an
    /// object key, a file name or a server's message can hold anything) is not a refusal.
    pub fn parse(text: &str) -> Option<ConfirmNeed> {
        let inner = text.strip_prefix(BUCKET_CONFIRM)?.strip_prefix(" (")?.strip_suffix(')')?;
        let mut parts = inner.split(", ");
        let files = parts.next()?.split(' ').next()?.parse().ok()?;
        let bytes = parts.next()?;
        let bytes = bytes.strip_prefix("at least ").unwrap_or(bytes).split(' ').next()?.parse().ok()?;
        let mut next = parts.next()?;
        let mut unknown = 0;
        if let Some(n) = next.strip_suffix(" of unknown size") {
            unknown = n.parse().ok()?;
            next = parts.next()?;
        }
        let limit = DownloadLimit::named(next.strip_prefix("limit ")?)?;
        let need = ConfirmNeed { files, bytes, unknown, limit };
        (need.text() == text).then_some(need)
    }

    /// Command `command`'s refusal: an error of kind [`crate::ErrorKind::ConfirmDownloads`] that carries this.
    pub fn refusal(self, command: &str) -> crate::EngineError {
        crate::EngineError::ConfirmDownloads { need: self, msg: format!("{command}: {}", self.text()) }
    }

    /// `{files, bytes, unknown, limit}`, as a reply that carries a refusal gives it (`confirmDownloads`).
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"files": self.files, "bytes": self.bytes, "unknown": self.unknown, "limit": self.limit.name()})
    }
}

/// What a [`BUCKET_CONFIRM`] refusal would download, when the whole of `error` is one ([`ConfirmNeed::parse`]). For
/// errors that only travel as text (a render's failure, an export's); a command's error is told by its kind.
pub fn confirm_of(error: &str) -> Option<ConfirmNeed> {
    ConfirmNeed::parse(error)
}

/// [`confirm_of`] for the text of an error of command `command`, which has the command's name in front
/// (`<command>: `). Nothing else may come before or after the refusal.
pub fn confirm_of_command(command: &str, error: &str) -> Option<ConfirmNeed> {
    ConfirmNeed::parse(error.strip_prefix(command).and_then(|rest| rest.strip_prefix(": ")).unwrap_or(error))
}

/// The catalog paths of the photos `ids` whose original is in a bucket, and the size the catalog records for each
/// (what the file was when it was added; none recorded: left out). The size an action's downloads are counted with
/// when this computer's object index doesn't know the object ([`BucketStore::download_need`]).
pub fn catalog_sizes(s: &crate::Session, ids: &[lightcraft_catalog::PhotoId]) -> (Vec<String>, std::collections::HashMap<String, u64>) {
    let mut sizes = std::collections::HashMap::new();
    let paths = ids
        .iter()
        .filter_map(|id| {
            let ph = s.catalog.photo(*id)?;
            let lightcraft_catalog::Source::File { path } = &ph.source else { return None };
            if !is_bucket_path(path) {
                return None;
            }
            if ph.file_size > 0 {
                sizes.insert(path.clone(), ph.file_size);
            }
            Some(path.clone())
        })
        .collect();
    (paths, sizes)
}

/// The rule for an action that reads the originals of photos `ids`: when those in a bucket and not on this computer
/// are past one of this computer's two limits ([`BucketStore::limit_hit`]), it is
/// refused ([`confirm_text`]: how many, how many bytes and which limit) unless the person `agreed` (the action's
/// `allowDownloads: true`). The answer is kept while the action's work runs: with it, the originals agreed to
/// download whatever their size.
#[cfg(not(target_arch = "wasm32"))]
pub fn confirm_photos(
    s: &crate::Session,
    ids: &[lightcraft_catalog::PhotoId],
    agreed: bool,
) -> Result<Option<std::sync::Arc<DownloadsAllowed>>, ConfirmNeed> {
    let Some(store) = s.bucket.clone() else { return Ok(None) };
    let (paths, sizes) = catalog_sizes(s, ids);
    if paths.is_empty() {
        return Ok(None);
    }
    Ok(store.confirm_downloads(&paths, &|path| sizes.get(path).copied(), agreed)?.map(std::sync::Arc::new))
}

/// No buckets on the web: nothing to agree to.
#[cfg(target_arch = "wasm32")]
pub struct DownloadsAllowed;

#[cfg(target_arch = "wasm32")]
pub fn confirm_photos(
    _: &crate::Session,
    _: &[lightcraft_catalog::PhotoId],
    _: bool,
) -> Result<Option<std::sync::Arc<DownloadsAllowed>>, ConfirmNeed> {
    Ok(None)
}

/// Whether a command's params say the person agreed to the whole downloads it needs (`allowDownloads: true`).
pub fn downloads_agreed(p: &serde_json::Value) -> bool {
    p.get("allowDownloads").and_then(serde_json::Value::as_bool) == Some(true)
}

/// The refusal for a feature that needs a local file: `"<what> isn't available for a photo in a bucket"`.
pub fn refusal(what: &str) -> String {
    format!("{what} isn't available for a photo in a bucket")
}

/// Whether photo `p`'s original is in a bucket.
pub fn photo_in_bucket(p: &lightcraft_catalog::Photo) -> bool {
    matches!(&p.source, lightcraft_catalog::Source::File { path } if is_bucket_path(path))
}

/// `Err(refusal(what))` when any of `ids` is a photo in a bucket: the early check of a command that would treat its
/// original as a local file.
pub fn refuse_bucket_photos(s: &crate::Session, ids: &[lightcraft_catalog::PhotoId], what: &str) -> Result<(), String> {
    if ids.iter().filter_map(|id| s.catalog.photo(*id)).any(|p| photo_in_bucket(p)) { Err(refusal(what)) } else { Ok(()) }
}

/// `Err(refusal(what))` when `path` is in a bucket (a location, or a "folder" of one: anything under [`SCHEME`]): the
/// early check of a command that takes a folder or file path and would act on it on disk.
pub fn refuse_bucket_place(path: &str, what: &str) -> Result<(), String> {
    if path.trim_start().starts_with(SCHEME) { Err(refusal(what)) } else { Ok(()) }
}

/// The path a file made from the original at `path` is named after and written beside: `path` itself for a local
/// original. Nothing is written to a bucket, so for an original in one it is `Originals/<the key's file name>` in the
/// open library's folder (created), and an error without a library on disk.
pub fn output_beside(s: &crate::Session, path: &str) -> Result<String, String> {
    let Some(l) = Location::parse(path) else { return Ok(path.to_string()) };
    let dir = s
        .library
        .as_ref()
        .filter(|lib| lib.on_disk)
        .map(|lib| lib.dir.join("Originals"))
        .ok_or_else(|| "a photo in a bucket needs a library on disk to write files made from it into".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = l.file_name().replace(['\\', ':'], "_");
    let name = if name.trim_matches('.').is_empty() { "photo".to_string() } else { name };
    Ok(dir.join(name).to_string_lossy().into_owned())
}

#[cfg(test)]
mod location_tests {
    use super::*;

    #[test]
    fn locations_round_trip_whatever_the_key_holds() {
        let keys = [
            "adopt/test-shots/01-arw/DSC00001.ARW",
            "a folder/with spaces/photo 1.jpg",
            "ünïcødé/写真/фото.HIF",
            "odd/#hash?query=1&x#y.dng",
            "s3://other-bucket/looks-like-a-url.jpg",
            "bucket://nested/path.raf",
            "/leading/slash.cr3",
            "trailing/",
        ];
        for key in keys {
            let l = Location::new("main-2", key);
            let path = l.to_path();
            assert!(is_bucket_path(&path), "{path}");
            assert_eq!(Location::parse(&path), Some(l.clone()), "{path}");
            assert_eq!(Location::parse(&path).map(|l| l.key), Some(key.to_string()));
        }
    }

    #[test]
    fn only_a_reference_and_a_key_make_a_location() {
        for not in [
            "",
            "/Users/me/photo.jpg",
            "C:\\photos\\a.jpg",
            "bucket://",
            "bucket://main",
            "bucket://main/",
            "bucket:///key.jpg",
            "bucket://Main/key.jpg",
            "bucket://has_underscore/key.jpg",
            "bucket://a-reference-id-longer-than-32-chars/key.jpg",
            "s3://bucket/key.jpg",
            "BUCKET://main/key.jpg",
        ] {
            assert!(Location::parse(not).is_none(), "{not}");
        }
        assert!(valid_ref_id(&"a".repeat(MAX_REF)));
    }

    const MAX_REF: usize = location::MAX_REF_ID;

    #[test]
    fn display_uses_the_providers_scheme_and_never_the_reference() {
        let r = |provider: &str| BucketRef { id: "main".into(), provider: provider.into(), bucket: "photos-1".into(), ..Default::default() };
        let path = Location::new("main", "a b/c.ARW").to_path();
        assert_eq!(display_path(&[r("s3")], &path), "s3://photos-1/a b/c.ARW");
        assert_eq!(display_path(&[r("r2")], &path), "r2://photos-1/a b/c.ARW");
        assert_eq!(display_path(&[r("b2")], &path), "b2://photos-1/a b/c.ARW");
        // a reference the library no longer has, and a local path, show as they are
        assert_eq!(display_path(&[], &path), path);
        assert_eq!(display_path(&[r("s3")], "/x/y.jpg"), "/x/y.jpg");
        assert_eq!(Location::new("m", "dir/IMG.HIF").extension(), "hif");
        assert_eq!(Location::new("m", "dir/.hidden").extension(), "");
    }
}

#[cfg(test)]
thread_local! {
    /// Where `bucket.import` fails in a test: `import` (the import itself, after adding its photos), `rename`.
    pub(crate) static IMPORT_FAIL_AT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// No buckets on the web: [`crate::Session::with_bucket`] installs nothing there (callers shared with the desktop build
/// stay as they are).
#[cfg(target_arch = "wasm32")]
impl crate::Session {
    pub fn with_bucket(self) -> Self {
        self
    }
}

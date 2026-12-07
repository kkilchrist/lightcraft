//! Originals waiting for their upload: until its upload is verified, the copy here may be an original's only copy, so
//! this folder is kept apart from the cache of originals and nothing that cleans the cache ever looks in it.
//!
//! The folder is this computer's ([`pending_root`]): `$LIGHTCRAFT_BUCKET_PENDING_DIR`, else `bucket-pending` in the
//! machine folder ([`super::machine::machine_dir`]: LightCraft's settings folder, never an OS cache folder a cleaner may
//! empty). Its layout:
//!
//! ```text
//! .lightcraft-bucket-pending      marker: the folder is ours
//! <id>.<ext>                      the original (id: 64 hex, from the destination bucket, reference and key)
//! <id>.json                       its record: destination, reference, key, profiles, name, size, sha256 …
//! <id>.lock                       held (advisory lock) by the one process uploading or moving it
//! incoming/<…>.partial            a copy being made (removed when stale)
//! batches/<batch>/batch.json      an import's files, for its manifest; done-<id>.json per file in the bucket
//! ```
//!
//! Each original has its own record, written atomically beside it after the file is in place: the set of waiting
//! uploads is whatever records the folder holds, so no shared index can lose them, any number of processes can add
//! originals at once, and a crash at any point leaves either a record with its file, or a file with no record (never
//! the only copy of an imported photo: the import runs after the record is written). A record whose file is gone is
//! kept and reported. Only a verified upload ends an original's stay: its file goes into the cache (or is deleted if
//! the cache can't take it), and only then is its record removed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::{Destination, Location};

/// The environment variable that sets this computer's folder of originals waiting for their upload.
pub const PENDING_DIR_ENV: &str = "LIGHTCRAFT_BUCKET_PENDING_DIR";

/// The marker of a folder this app made for waiting originals.
pub const MARKER: &str = ".lightcraft-bucket-pending";

const FORMAT: &str = "lightcraft-bucket-pending";
const INCOMING: &str = "incoming";
const BATCHES: &str = "batches";
/// A copy in `incoming/` older than this is a crash's leftover.
const STALE: std::time::Duration = std::time::Duration::from_secs(3600);

/// The folder: `$LIGHTCRAFT_BUCKET_PENDING_DIR` (absolute) unless the host chose the machine folder, else
/// `bucket-pending` in the machine folder.
pub fn pending_root(machine: Option<&Path>, host: bool) -> Option<PathBuf> {
    let env = (!host).then(|| std::env::var_os(PENDING_DIR_ENV)).flatten().map(PathBuf::from).filter(|p| p.is_absolute());
    env.or_else(|| machine.map(|m| m.join("bucket-pending")))
}

/// The record beside each waiting original.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Record {
    pub format: String,
    pub version: u32,
    /// The reference id it was imported under (its photo's location is `bucket://<reference>/<key>`).
    pub reference: String,
    pub key: String,
    /// The bucket it goes to, as this computer's credentials resolved it at import (`None`: an original pinned by a
    /// version that didn't keep it; it waits until `bucket.uploads {confirm}`).
    pub destination: Option<Destination>,
    /// The profiles that read and write that bucket on this computer (`None`: those of the open library's reference of
    /// the same id, which must resolve to the same bucket).
    pub read_profile: Option<String>,
    pub write_profile: Option<String>,
    /// The original file name.
    pub name: String,
    pub size: u64,
    pub sha256: String,
    /// Empty when not known (an original moved from an older layout is hashed again before its upload).
    pub md5: String,
    pub captured: Option<String>,
    /// The import it belongs to (its manifest).
    pub batch: Option<String>,
    /// The library it was imported into (its folder), for people.
    pub library: String,
    /// When it was made (UTC, RFC 3339).
    pub created: String,
}

impl Record {
    pub fn path(&self) -> String {
        Location::new(&self.reference, &self.key).to_path()
    }
}

/// One waiting original.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub record: Record,
    pub file: PathBuf,
}

/// What a scan found besides the waiting originals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub items: Vec<Item>,
    /// Records whose file is gone (kept: reported, never uploaded).
    pub missing: Vec<Item>,
    /// Files with no record (a copy a crash left before its record: never an imported photo's only copy). Kept.
    pub orphans: usize,
    /// Records that don't parse (kept as they are, named in the log).
    pub unreadable: usize,
}

/// The folder in use. Cheap to clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDir {
    dir: PathBuf,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn now_rfc3339() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The id of the original that goes to `destination` as `reference`'s `key`.
pub fn item_id(destination: Option<&Destination>, reference: &str, key: &str) -> String {
    let d = destination.map(|d| format!("{}\n{}\n{}", d.provider, d.endpoint, d.bucket)).unwrap_or_default();
    lightcraft_bucket::sigv4::sha256_hex(format!("{d}\n{reference}\n{key}").as_bytes())
}

/// The data file's extension for `key`: its own in lower case when it is a short plain one, else `bin`.
fn ext_of(key: &str) -> String {
    let e = Location::new("x", key).extension();
    if (1..=8).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()) { e } else { "bin".into() }
}

/// A held lock on one waiting original: only its holder uploads or moves it. Released (and its lock file removed when
/// the original is done) on drop; the system releases it if the process dies.
pub struct ItemLock {
    file: std::fs::File,
    path: PathBuf,
    remove: bool,
}

impl Drop for ItemLock {
    fn drop(&mut self) {
        if self.remove {
            // (removed before the unlock: a process that opened it meanwhile gets the lock on a file that no longer
            // has a name, then finds no record and leaves it)
            let _ = std::fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

/// What staging a local file made.
#[derive(Clone, Debug)]
pub struct Staged {
    pub item: Item,
    /// Made now (false: the same original was already waiting).
    pub created: bool,
    pub md5: String,
}

/// An import's record, for its manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BatchRecord {
    pub reference: String,
    pub prefix: String,
    pub destination: Option<Destination>,
    pub read_profile: Option<String>,
    pub write_profile: Option<String>,
    /// The ids of its originals.
    pub ids: Vec<String>,
}

/// One of an import's files, in the bucket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DoneRecord {
    pub key: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub captured: Option<String>,
    pub uploaded: bool,
}

impl PendingDir {
    /// Use `dir` as the folder: made (with [`MARKER`]) when missing and its drive is there, marked when empty, accepted
    /// when marked; refused when it is a link, not a folder, a folder of other files, or on a drive that isn't
    /// connected. Copies a crash left in `incoming/` long ago are removed.
    pub fn open(dir: &Path) -> Result<PendingDir, String> {
        let shown = dir.display();
        if !dir.is_absolute() {
            return Err(format!("{shown}: the folder of originals waiting for their upload must be an absolute path"));
        }
        if let Some(why) = super::machine::missing_volume(dir) {
            return Err(why);
        }
        let p = PendingDir { dir: dir.to_path_buf() };
        match std::fs::symlink_metadata(dir) {
            // (made when the first original is put there: opening a library makes no folder)
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(p),
            Err(e) => return Err(format!("{shown}: {e}")),
            Ok(m) if m.file_type().is_symlink() => return Err(format!("{shown} is a symbolic link: choose the folder it points to")),
            Ok(m) if !m.is_dir() => return Err(format!("{shown} isn't a folder")),
            Ok(_) => {}
        }
        p.ensure()?;
        p.remove_stale_incoming();
        Ok(p)
    }

    /// Make the folder (and its marker and sub-folders) when it isn't there yet; refuse one that isn't ours.
    fn ensure(&self) -> Result<(), String> {
        // (one at a time in this process: two imports staging at once would each find the other's half-made folder)
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = self.dir.as_path();
        if std::fs::symlink_metadata(dir.join(MARKER)).is_ok_and(|m| m.is_file()) && dir.join(INCOMING).is_dir() && dir.join(BATCHES).is_dir() {
            return Ok(());
        }
        let shown = dir.display();
        if let Some(why) = super::machine::missing_volume(dir) {
            return Err(why);
        }
        if std::fs::symlink_metadata(dir).is_err() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{shown}: {e}"))?;
        }
        let marker = dir.join(MARKER);
        if std::fs::symlink_metadata(&marker).map(|m| m.is_file()).unwrap_or(false) {
        } else if std::fs::read_dir(dir).map_err(|e| format!("{shown}: {e}"))?.next().is_none() {
            std::fs::write(&marker, b"LightCraft keeps originals waiting for their upload to a bucket here. Don't delete them.\n")
                .map_err(|e| format!("{shown}: {e}"))?;
        } else {
            return Err(format!("{shown} isn't empty and isn't LightCraft's folder of originals waiting for upload (no {MARKER})"));
        }
        for sub in [INCOMING, BATCHES] {
            std::fs::create_dir_all(dir.join(sub)).map_err(|e| format!("{}: {e}", dir.join(sub).display()))?;
        }
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn data_path(&self, id: &str, key: &str) -> PathBuf {
        self.dir.join(format!("{id}.{}", ext_of(key)))
    }

    /// `incoming/*.partial` regular files older than an hour (a copy in progress is newer).
    fn remove_stale_incoming(&self) {
        let Ok(rd) = std::fs::read_dir(self.dir.join(INCOMING)) else { return };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            let old = m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STALE);
            if m.is_file() && old && e.file_name().to_str().is_some_and(|n| n.ends_with(".partial")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Every waiting original, from the records in the folder.
    pub fn scan(&self) -> Scan {
        let mut scan = Scan::default();
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return scan };
        let mut data: Vec<String> = Vec::new();
        for e in rd.flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            if !std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_file()) {
                continue;
            }
            match name.split_once('.') {
                Some((id, "json")) if is_hex64(id) => match self.read_record(id) {
                    Some(record) => {
                        let file = self.data_path(id, &record.key);
                        let item = Item { id: id.to_string(), record, file };
                        if std::fs::symlink_metadata(&item.file).is_ok_and(|m| m.is_file()) {
                            scan.items.push(item);
                        } else {
                            log::warn!("bucket pending: {} has a record but its file is gone", item.record.path());
                            scan.missing.push(item);
                        }
                    }
                    None => scan.unreadable += 1,
                },
                Some((id, "lock")) if is_hex64(id) => {}
                Some((id, _)) if is_hex64(id) => data.push(id.to_string()),
                _ => {}
            }
        }
        scan.orphans = data.iter().filter(|id| !self.record_path(id).exists()).count();
        scan.items.sort_by_key(|a| a.record.path());
        scan
    }

    /// The record of `id`, when it is there and reads.
    pub fn read_record(&self, id: &str) -> Option<Record> {
        let file = self.record_path(id);
        let bytes = std::fs::read(&file).ok()?;
        match serde_json::from_slice::<Record>(&bytes) {
            Ok(r) if r.format == FORMAT && super::valid_ref_id(&r.reference) && !r.key.is_empty() => Some(r),
            Ok(_) => {
                log::warn!("bucket pending: {} isn't a record of a waiting original; left as it is", file.display());
                None
            }
            Err(e) => {
                log::warn!("bucket pending: {} doesn't read ({e}); left as it is", file.display());
                None
            }
        }
    }

    /// Write `record` as `id`'s record, atomically.
    pub fn write_record(&self, id: &str, record: &Record) -> Result<(), String> {
        let mut r = record.clone();
        r.format = FORMAT.into();
        r.version = 1;
        let bytes = serde_json::to_vec_pretty(&r).map_err(|e| e.to_string())?;
        let path = self.record_path(id);
        lightcraft_catalog::safe_file::write_atomic(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The item of `id` as the folder has it now (`None`: done, or never there).
    pub fn item(&self, id: &str) -> Option<Item> {
        let record = self.read_record(id)?;
        let file = self.data_path(id, &record.key);
        Some(Item { id: id.to_string(), record, file })
    }

    /// Hold `id`: `None` while another process (or another holder in this one) has it.
    pub fn lock(&self, id: &str) -> Result<Option<ItemLock>, String> {
        let path = self.dir.join(format!("{id}.lock"));
        let file =
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ItemLock { file, path, remove: false })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Copy the local file `src` in, hashing it as it is read (its SHA-256 names the object: the bytes uploaded are the
    /// bytes hashed, whatever happens to `src` later), and write its record. `record` is completed with the key
    /// (`key_for(sha256)`), size and digests. The same original already waiting is kept (`created: false`).
    pub fn stage(
        &self,
        src: &Path,
        mut record: Record,
        key_for: impl FnOnce(&str) -> String,
        cancel: &AtomicBool,
        progress: Option<&AtomicU64>,
    ) -> Result<Staged, String> {
        self.ensure()?;
        static N: AtomicU64 = AtomicU64::new(0);
        let tmp = self.dir.join(INCOMING).join(format!(
            "{}-{}-{}.partial",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let copied = copy_hashing(src, &tmp, cancel, progress);
        let (size, sha256, md5) = match copied {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        record.key = key_for(&sha256);
        record.size = size;
        record.sha256 = sha256;
        record.md5 = md5.clone();
        if record.created.is_empty() {
            record.created = now_rfc3339();
        }
        let id = item_id(record.destination.as_ref(), &record.reference, &record.key);
        if let Some(existing) = self.item(&id)
            && existing.file.is_file()
        {
            let _ = std::fs::remove_file(&tmp);
            return Ok(Staged { item: existing, created: false, md5 });
        }
        let file = self.data_path(&id, &record.key);
        // the file first, then its record: a crash between leaves a file with no record, never a record of nothing
        std::fs::rename(&tmp, &file).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", file.display())
        })?;
        self.write_record(&id, &record)?;
        Ok(Staged { item: Item { id, record, file }, created: true, md5 })
    }

    /// Bring in a file already on this computer under a key it already has (an original an older version kept pinned in
    /// the cache): copied (the source stays until the caller removes it), and its record written.
    pub fn adopt(&self, src: &Path, mut record: Record) -> Result<Item, String> {
        self.ensure()?;
        let id = item_id(record.destination.as_ref(), &record.reference, &record.key);
        if let Some(existing) = self.item(&id)
            && existing.file.is_file()
        {
            return Ok(existing);
        }
        let tmp = self.dir.join(INCOMING).join(format!("adopt-{}-{id}.partial", std::process::id()));
        let (size, sha256, md5) = copy_hashing(src, &tmp, &AtomicBool::new(false), None).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        if !record.sha256.is_empty() && record.sha256 != sha256 {
            log::warn!("bucket pending: {} isn't the content its record names; kept, its upload will say so", record.path());
        }
        record.size = size;
        if record.sha256.is_empty() {
            record.sha256 = sha256;
        }
        record.md5 = md5;
        if record.created.is_empty() {
            record.created = now_rfc3339();
        }
        let file = self.data_path(&id, &record.key);
        std::fs::rename(&tmp, &file).map_err(|e| format!("{}: {e}", file.display()))?;
        self.write_record(&id, &record)?;
        Ok(Item { id, record, file })
    }

    /// Take back an original this caller staged that won't be uploaded (its import didn't add it): removed with its
    /// record, unless another process holds it (then it is uploaded: nothing is lost either way).
    pub fn discard(&self, item: &Item) -> bool {
        let Ok(Some(mut lock)) = self.lock(&item.id) else { return false };
        let _ = std::fs::remove_file(&item.file);
        let _ = std::fs::remove_file(self.record_path(&item.id));
        lock.remove = true;
        true
    }

    /// The end of a verified upload, under `lock`: `keep` is handed the file (to put it into the cache of originals; it
    /// may move it), whatever is left of it is deleted, and only then is the record removed.
    pub fn finish(&self, item: &Item, mut lock: ItemLock, keep: impl FnOnce(&Path)) -> Result<(), String> {
        if item.file.is_file() {
            keep(&item.file);
        }
        match std::fs::remove_file(&item.file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // (kept with its record: the next attempt finds the object in the bucket and ends here again)
            Err(e) => return Err(format!("{}: {e}", item.file.display())),
        }
        std::fs::remove_file(self.record_path(&item.id))
            .or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
            .map_err(|e| e.to_string())?;
        lock.remove = true;
        Ok(())
    }

    fn batch_dir(&self, batch: &str) -> Option<PathBuf> {
        (!batch.is_empty() && batch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).then(|| self.dir.join(BATCHES).join(batch))
    }

    /// Record an import's files, for its manifest.
    pub fn write_batch(&self, batch: &str, record: &BatchRecord) -> Result<(), String> {
        let dir = self.batch_dir(batch).ok_or("a batch id is letters, digits and -")?;
        self.ensure()?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let bytes = serde_json::to_vec_pretty(record).map_err(|e| e.to_string())?;
        lightcraft_catalog::safe_file::write_atomic(&dir.join("batch.json"), &bytes).map_err(|e| e.to_string())
    }

    /// Record that `id` of `batch` is in the bucket.
    pub fn record_done(&self, batch: &str, id: &str, done: &DoneRecord) -> Result<(), String> {
        let dir = self.batch_dir(batch).ok_or("a batch id is letters, digits and -")?;
        if !dir.is_dir() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(done).map_err(|e| e.to_string())?;
        lightcraft_catalog::safe_file::write_atomic(&dir.join(format!("done-{id}.json")), &bytes).map_err(|e| e.to_string())
    }

    /// What `id` of `batch` came to, when it is in the bucket already.
    pub fn batch_done(&self, batch: &str, id: &str) -> Option<DoneRecord> {
        let dir = self.batch_dir(batch)?;
        std::fs::read(dir.join(format!("done-{id}.json"))).ok().and_then(|b| serde_json::from_slice(&b).ok())
    }

    /// The batches whose files are all in the bucket, with what each of them came to.
    pub fn complete_batches(&self) -> Vec<(String, BatchRecord, Vec<DoneRecord>)> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(self.dir.join(BATCHES)) else { return out };
        for e in rd.flatten() {
            let Some(batch) = e.file_name().to_str().map(str::to_string) else { continue };
            let Some(dir) = self.batch_dir(&batch).filter(|d| d.is_dir()) else { continue };
            let Some(record) = std::fs::read(dir.join("batch.json")).ok().and_then(|b| serde_json::from_slice::<BatchRecord>(&b).ok()) else {
                continue;
            };
            let done: Option<Vec<DoneRecord>> = record
                .ids
                .iter()
                .map(|id| std::fs::read(dir.join(format!("done-{id}.json"))).ok().and_then(|b| serde_json::from_slice(&b).ok()))
                .collect();
            if let Some(done) = done {
                out.push((batch, record, done));
            }
        }
        out
    }

    /// Hold `batch` while its manifest is written (`None`: another process is at it).
    pub fn lock_batch(&self, batch: &str) -> Option<ItemLock> {
        let dir = self.batch_dir(batch)?;
        let path = dir.with_extension("lock");
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        Some(ItemLock { file, path, remove: false })
    }

    /// Forget a batch whose manifest was written (its own files only).
    pub fn close_batch(&self, batch: &str, lock: Option<ItemLock>) {
        let Some(dir) = self.batch_dir(batch) else { return };
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let ours = e.file_name().to_str().is_some_and(|n| n == "batch.json" || (n.starts_with("done-") && n.ends_with(".json")));
                if ours {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&dir);
        if let Some(mut l) = lock {
            l.remove = true;
        }
    }
}

/// [`lightcraft_bucket_upload::copy_hashing`], worded for people: (size, SHA-256, MD5).
fn copy_hashing(src: &Path, dest: &Path, cancel: &AtomicBool, progress: Option<&AtomicU64>) -> Result<(u64, String, String), String> {
    let last = AtomicU64::new(0);
    let report = |n: u64| {
        if let Some(p) = progress {
            let prev = last.swap(n, Ordering::Relaxed);
            p.fetch_add(n.saturating_sub(prev), Ordering::Relaxed);
        }
    };
    match lightcraft_bucket_upload::copy_hashing(src, dest, cancel, &report) {
        Ok(h) => Ok((h.size, h.sha256, h.md5)),
        Err(lightcraft_bucket_upload::UploadError::Cancelled) => Err(super::BUCKET_CANCELLED.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-bucket-pending-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn record() -> Record {
        Record { reference: "main".into(), name: "a.jpg".into(), ..Record::default() }
    }

    /// What a crash can leave is never lost or mistaken: a file with no record is kept and counted, a record whose file
    /// is gone is reported and never uploaded, a record that doesn't read is left as it is, and an old copy in progress
    /// is removed. One process holds an original at a time.
    /// Opening the folder (every library open) makes nothing; the first original put there makes it, with its marker.
    #[test]
    fn the_folder_is_made_only_when_an_original_is_put_there() {
        let d = dir("lazy");
        let p = PendingDir::open(&d).unwrap();
        assert!(!d.exists(), "not made by opening");
        assert!(p.scan().items.is_empty());
        let src = std::env::temp_dir().join(format!("lc-bucket-pending-lazy-src-{}.jpg", std::process::id()));
        std::fs::write(&src, b"bytes").unwrap();
        p.stage(&src, record(), |sha| format!("lib/originals/{}/{sha}.jpg", &sha[..2]), &AtomicBool::new(false), None).unwrap();
        assert!(d.join(MARKER).is_file(), "made, with its marker");
        assert_eq!(p.scan().items.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn what_a_crash_leaves_is_kept_and_reported() {
        let root = dir("crash");
        let p = PendingDir::open(&root).unwrap();
        let src = root.parent().unwrap().join(format!("lc-pending-src-{}", std::process::id()));
        std::fs::write(&src, b"original bytes").unwrap();
        let st = p.stage(&src, record(), |sha| format!("lib/originals/{}/{sha}.jpg", &sha[..2]), &AtomicBool::new(false), None).unwrap();
        assert!(st.created && st.item.file.is_file());
        assert!(!p.stage(&src, record(), |sha| format!("lib/originals/{}/{sha}.jpg", &sha[..2]), &AtomicBool::new(false), None).unwrap().created);
        // a crash between the file and its record
        std::fs::write(root.join(format!("{}.arw", "b".repeat(64))), b"orphan").unwrap();
        // a record whose file was removed by hand
        let gone = Record { key: "lib/originals/cc/gone.jpg".into(), ..record() };
        p.write_record(&"c".repeat(64), &gone).unwrap();
        // a record that doesn't read
        std::fs::write(root.join(format!("{}.json", "d".repeat(64))), b"{").unwrap();
        // a copy a crash left long ago
        let stale = root.join(INCOMING).join("1-2-3.partial");
        std::fs::write(&stale, b"x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options().write(true).open(&stale).unwrap().set_modified(old).unwrap();
        let p = PendingDir::open(&root).unwrap();
        let scan = p.scan();
        assert_eq!(scan.items.len(), 1);
        assert_eq!((scan.orphans, scan.missing.len(), scan.unreadable), (1, 1, 1), "{scan:?}");
        assert!(root.join(format!("{}.arw", "b".repeat(64))).is_file(), "an orphan is never removed");
        assert_eq!(std::fs::read(root.join(format!("{}.json", "d".repeat(64)))).unwrap(), b"{");
        assert!(!stale.exists());
        // one holder at a time (another process, or another worker)
        let held = p.lock(&st.item.id).unwrap().unwrap();
        assert!(p.lock(&st.item.id).unwrap().is_none());
        assert!(!p.discard(&st.item), "a held original isn't taken back");
        // finishing removes the file first, then the record
        let mut kept = None;
        p.finish(&st.item, held, |f| kept = Some(std::fs::read(f).unwrap())).unwrap();
        assert_eq!(kept.as_deref(), Some(&b"original bytes"[..]));
        assert!(p.item(&st.item.id).is_none() && !st.item.file.exists());
        let _ = std::fs::remove_file(&src);
    }

    /// The folder is refused when it is someone else's, or on a drive that isn't connected (never made in its place).
    #[test]
    fn a_folder_that_isnt_ours_or_isnt_there_is_refused() {
        let theirs = dir("theirs");
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("notes.txt"), b"mine").unwrap();
        assert!(PendingDir::open(&theirs).unwrap_err().contains("isn't empty"));
        let gone = PathBuf::from("/Volumes/lightcraft-test-no-such-drive-2/pending");
        assert!(PendingDir::open(&gone).unwrap_err().contains("isn't connected"));
        assert!(!gone.exists());
    }
}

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
//! <id>.lock                       held (advisory lock) by the one process uploading, moving or taking it back
//! <id>.done                       its record, once its upload was verified and while its file is put away
//! incoming/<token>-<n>.partial    a copy being made (removed once its process is gone)
//! incoming/<token>.owner          held by the running process `<token>` ([`super::owner`])
//! claims/<nonce>.lock             held by a running import while it decides which originals it keeps
//! claims/<nonce>/<id>             that import's claim on original `<id>`
//! batches/<batch>/batch.json      an import's files, for its manifest; done-<id>.json per file in the bucket
//! ```
//!
//! An import stages its originals as `staging` and claims each one. While an original is staging and any import still
//! claims it, no upload starts. The import then keeps it (the record stops being `staging`: it is uploaded) or takes it
//! back: removed only when it is still staging and no other import, running or crashed, claims it. A crashed import's
//! claims count as keeping (its photos may have been added): its originals are uploaded.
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
const CLAIMS: &str = "claims";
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
    /// Staged by an import that hasn't said yet whether it keeps it: not uploaded while an import claims it.
    pub staging: bool,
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

/// What an import that kept an original found ([`PendingDir::keep`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// Waiting for its upload (as the folder has it now).
    Waiting(Box<Item>),
    /// Already in the bucket: another process uploaded it.
    InBucket,
}

/// The folder in use. Cheap to clone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDir {
    dir: PathBuf,
    /// The list (on the system disk, in this computer's folder) of the folders of waiting originals LightCraft made:
    /// one of them gone is on a drive that isn't connected (or was removed by hand), never made afresh
    /// ([`Self::remembered_in`]).
    made: Option<PathBuf>,
}

/// The name of the list of folders of waiting originals made on this computer, in its folder ([`PendingDir::remembered_in`]).
pub const MADE_LIST: &str = "bucket-pending-made.txt";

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

/// Whether the import `nonce` (its claims in `dir`) is running: its lock is held.
fn claim_running(dir: &Path, nonce: &str) -> bool {
    let lock_path = dir.join(format!("{nonce}.lock"));
    let Ok(f) = std::fs::OpenOptions::new().write(true).open(&lock_path) else { return false };
    match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        // (can't tell: taken as running)
        Err(_) => true,
    }
}

/// An import's claims on the originals it staged, from staging until it keeps or takes back each one: while it claims
/// a staging original, no upload starts and no other import removes it. Its lock is held while it lives (the system
/// releases it if the process dies; its claims then count as keeping, see [`PendingDir::settle_crashed_claims`]).
/// Dropped with claims left (an import that ended without saying): those originals are kept and uploaded.
pub struct Claim {
    pending: PendingDir,
    nonce: String,
    lock: Option<std::fs::File>,
    ids: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl Claim {
    fn entry(&self, id: &str) -> PathBuf {
        self.pending.dir.join(CLAIMS).join(&self.nonce).join(id)
    }

    fn add(&self, id: &str) -> Result<(), String> {
        let e = self.entry(id);
        std::fs::write(&e, b"").map_err(|err| format!("{}: {err}", e.display()))?;
        self.ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string());
        Ok(())
    }

    fn forget(&self, id: &str) {
        let _ = std::fs::remove_file(self.entry(id));
        self.ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
    }

    /// Whether this claims `id`.
    pub fn holds(&self, id: &str) -> bool {
        self.ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(id)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let left: Vec<String> = self.ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().cloned().collect();
        let mut all = true;
        for id in left {
            // (when in doubt an original is kept: uploaded)
            if self.pending.stop_staging(&id) {
                self.forget(&id);
            } else {
                all = false;
            }
        }
        let dir = self.pending.dir.join(CLAIMS);
        if all {
            let _ = std::fs::remove_dir(dir.join(&self.nonce));
        }
        if let Some(f) = self.lock.take() {
            if all {
                let _ = std::fs::remove_file(dir.join(format!("{}.lock", self.nonce)));
            }
            let _ = f.unlock();
        }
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
    /// What each of them is (as `ids`), for the manifest of one another process uploaded.
    pub files: Vec<DoneRecord>,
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
        let p = PendingDir { dir: dir.to_path_buf(), made: None };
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

    /// Keep the folders made in the list `list` (a file on the system disk, [`MADE_LIST`] in this computer's folder),
    /// and refuse to make one again that it names: a folder of waiting originals that was there and is gone is on a
    /// drive that isn't connected, whatever its mount point (a fresh folder there would hide the real one's only
    /// copies once the drive is back), or was removed by hand (take it out of the list to start afresh). A folder in
    /// use already is added.
    pub fn remembered_in(mut self, list: Option<PathBuf>) -> PendingDir {
        self.made = list;
        if std::fs::symlink_metadata(self.dir.join(MARKER)).is_ok_and(|m| m.is_file()) {
            self.remember();
        }
        self
    }

    /// Whether the list names this folder as one LightCraft made.
    fn was_made(&self) -> bool {
        let Some(list) = &self.made else { return false };
        let me = self.dir.to_string_lossy();
        std::fs::read_to_string(list).is_ok_and(|t| t.lines().any(|l| l == me))
    }

    /// Add this folder to the list (once).
    fn remember(&self) {
        let Some(list) = &self.made else { return };
        if self.was_made() {
            return;
        }
        let line = format!("{}\n", self.dir.to_string_lossy());
        let wrote =
            std::fs::OpenOptions::new().create(true).append(true).open(list).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        if let Err(e) = wrote {
            log::warn!("{}: {e}", list.display());
        }
    }

    /// Why this folder, once made here, must not be made again now (it is gone).
    fn gone(&self) -> Option<String> {
        (std::fs::symlink_metadata(&self.dir).is_err() && self.was_made()).then(|| {
            format!(
                "{}: the folder of originals waiting to upload was here and is gone: is its drive connected? (if it was removed on purpose, take it out of {})",
                self.dir.display(),
                self.made.as_deref().map(|l| l.display().to_string()).unwrap_or_default()
            )
        })
    }

    /// Make the folder (and its marker and sub-folders) when it isn't there yet; refuse one that isn't ours.
    fn ensure(&self) -> Result<(), String> {
        // (one at a time in this process: two imports staging at once would each find the other's half-made folder)
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = self.dir.as_path();
        if std::fs::symlink_metadata(dir.join(MARKER)).is_ok_and(|m| m.is_file())
            && dir.join(INCOMING).is_dir()
            && dir.join(BATCHES).is_dir()
            && dir.join(CLAIMS).is_dir()
        {
            return Ok(());
        }
        let shown = dir.display();
        if let Some(why) = super::machine::missing_volume(dir).or_else(|| self.gone()) {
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
        for sub in [INCOMING, BATCHES, CLAIMS] {
            std::fs::create_dir_all(dir.join(sub)).map_err(|e| format!("{}: {e}", dir.join(sub).display()))?;
        }
        self.remember();
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where an upload writes its temporary files (a manifest before it is sent): `incoming/`, whose leftovers of a
    /// crash are removed as the copies' are, never the folder's root.
    pub fn work_dir(&self) -> Result<PathBuf, String> {
        self.ensure()?;
        Ok(self.dir.join(INCOMING))
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn data_path(&self, id: &str, key: &str) -> PathBuf {
        self.dir.join(format!("{id}.{}", ext_of(key)))
    }

    /// `incoming/*.partial` regular files a process that is gone left (a copy in progress is its running process's);
    /// one with no owner to ask (an older version's) when older than an hour.
    fn remove_stale_incoming(&self) {
        let incoming = self.dir.join(INCOMING);
        let Ok(rd) = std::fs::read_dir(&incoming) else { return };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            // (an owner file of a process that ended: removed by the check itself)
            if m.is_file()
                && let Some(token) = name.strip_suffix(".owner")
                && token != super::owner::token()
            {
                let _ = super::owner::alive(&incoming, token);
                continue;
            }
            if !m.is_file() || !name.ends_with(".partial") {
                continue;
            }
            let gone = match super::owner::token_of(&name).and_then(|t| super::owner::alive(&incoming, t)) {
                Some(alive) => !alive,
                None => m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STALE),
            };
            if gone {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Every waiting original, from the records in the folder: an error when the folder can't be read (one not made
    /// yet holds nothing).
    pub fn scan(&self) -> Result<Scan, String> {
        let mut scan = Scan::default();
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            // (not made yet: nothing waits; one made before and gone is an error, never "nothing waits")
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && super::machine::missing_volume(&self.dir).is_none() && self.gone().is_none() => {
                return Ok(scan);
            }
            Err(e) => return Err(format!("{}: {e}", self.dir.display())),
        };
        let mut data: Vec<String> = Vec::new();
        let mut done: Vec<String> = Vec::new();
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
                Some((id, "done")) if is_hex64(id) => done.push(id.to_string()),
                Some((id, _)) if is_hex64(id) => data.push(id.to_string()),
                _ => {}
            }
        }
        for id in &done {
            self.clean_done(id);
        }
        scan.orphans = data.iter().filter(|id| !done.contains(id) && !self.record_path(id).exists()).count();
        scan.items.sort_by_key(|a| a.record.path());
        Ok(scan)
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
            // (the file locked must still be the one of that name: a holder that finished removes it, and a lock on the
            // removed file would be a second holder)
            Ok(()) if super::owner::same_file(&file, &path) => Ok(Some(ItemLock { file, path, remove: false })),
            Ok(()) => Ok(None),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// [`Self::lock`], trying again for up to `patience` (holders that only move or take back an original are quick).
    fn lock_within(&self, id: &str, patience: std::time::Duration) -> Result<Option<ItemLock>, String> {
        let until = std::time::Instant::now() + patience;
        loop {
            if let Some(l) = self.lock(id)? {
                return Ok(Some(l));
            }
            if std::time::Instant::now() >= until {
                return Ok(None);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Start an import's claims ([`Claim`]).
    pub fn claim(&self) -> Result<Claim, String> {
        self.ensure()?;
        let dir = self.dir.join(CLAIMS);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        static N: AtomicU64 = AtomicU64::new(0);
        let nonce = format!("{}-{}", super::owner::token(), N.fetch_add(1, Ordering::Relaxed));
        let lock_path = dir.join(format!("{nonce}.lock"));
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        lock.try_lock().map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let own = dir.join(&nonce);
        std::fs::create_dir_all(&own).map_err(|e| format!("{}: {e}", own.display()))?;
        Ok(Claim { pending: self.clone(), nonce, lock: Some(lock), ids: std::sync::Mutex::new(std::collections::BTreeSet::new()) })
    }

    /// The claims on `id` other than `except`'s: (any running import claims it, any claim at all, a crashed import's
    /// included).
    pub fn claims_on(&self, id: &str, except: Option<&str>) -> (bool, bool) {
        let (mut live, mut any) = (false, false);
        let dir = self.dir.join(CLAIMS);
        let Ok(rd) = std::fs::read_dir(&dir) else { return (false, false) };
        for e in rd.flatten() {
            let Some(nonce) = e.file_name().to_str().map(str::to_string) else { continue };
            if Some(nonce.as_str()) == except || !e.path().is_dir() || !e.path().join(id).is_file() {
                continue;
            }
            any = true;
            if claim_running(&dir, &nonce) {
                live = true;
            }
        }
        (live, any)
    }

    /// The claims of imports that are gone (a crash): each original they claimed that is still staging is kept (its
    /// photo may have been added): it is uploaded. Their claims are then removed.
    pub fn settle_crashed_claims(&self) {
        let dir = self.dir.join(CLAIMS);
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        for e in rd.flatten() {
            let Some(nonce) = e.file_name().to_str().map(str::to_string) else { continue };
            if !e.path().is_dir() {
                continue;
            }
            let lock_path = dir.join(format!("{nonce}.lock"));
            let held = match std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path) {
                Ok(f) if f.try_lock().is_ok() => f,
                _ => continue,
            };
            let mut left = false;
            for c in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let Some(id) = c.file_name().to_str().map(str::to_string) else { continue };
                if is_hex64(&id) && !self.stop_staging(&id) {
                    left = true;
                    continue;
                }
                let _ = std::fs::remove_file(c.path());
            }
            if !left {
                let _ = std::fs::remove_dir(e.path());
                let _ = std::fs::remove_file(&lock_path);
            }
            let _ = held.unlock();
        }
    }

    /// `id` is no longer staging (it is uploaded): whether that was done (false: another holder has it now).
    fn stop_staging(&self, id: &str) -> bool {
        let Ok(Some(_held)) = self.lock_within(id, std::time::Duration::from_secs(2)) else { return false };
        if let Some(mut r) = self.read_record(id)
            && r.staging
        {
            r.staging = false;
            return self.write_record(id, &r).is_ok();
        }
        true
    }

    /// Whether `item` may be uploaded now: not while it is staging and a running import claims it.
    pub fn uploadable(&self, item: &Item) -> bool {
        !item.record.staging || !self.claims_on(&item.id, None).0
    }

    /// Copy the local file `src` in, hashing it as it is read (its SHA-256 names the object: the bytes uploaded are the
    /// bytes hashed, whatever happens to `src` later), and write its record. `record` is completed with the key
    /// (`key_for(sha256)`), size and digests. The same original already waiting is kept (`created: false`).
    pub fn stage(
        &self,
        src: &Path,
        mut record: Record,
        key_for: impl FnOnce(&str) -> String,
        claim: &Claim,
        cancel: &AtomicBool,
        progress: Option<&AtomicU64>,
    ) -> Result<Staged, String> {
        self.ensure()?;
        let tmp = self.incoming_file()?;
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
        // claimed before anything is looked at: an import taking it back meanwhile sees the claim and leaves it
        if let Err(e) = claim.add(&id) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let reuse = |existing: Item| {
            let _ = std::fs::remove_file(&tmp);
            Ok(Staged { item: existing, created: false, md5: md5.clone() })
        };
        loop {
            let Some(held) = self.lock(&id).inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })?
            else {
                // held: by an upload (an original no import is deciding about: it stays until it is in the bucket), or
                // briefly by one that takes it back or moves it (waited for)
                if let Some(existing) = self.item(&id).filter(|i| !i.record.staging && i.file.is_file()) {
                    return reuse(existing);
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&tmp);
                    claim.forget(&id);
                    return Err(super::BUCKET_CANCELLED.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            };
            if let Some(existing) = self.item(&id)
                && existing.file.is_file()
            {
                drop(held);
                return reuse(existing);
            }
            let file = self.data_path(&id, &record.key);
            record.staging = true;
            // the file first, then its record: a crash between leaves a file with no record, never a record of nothing
            std::fs::rename(&tmp, &file).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("{}: {e}", file.display())
            })?;
            if let Err(e) = self.write_record(&id, &record) {
                // (no record could be written, a full disk: the copy is this import's alone, so it goes)
                let _ = std::fs::remove_file(&file);
                return Err(e);
            }
            drop(held);
            return Ok(Staged { item: Item { id, record, file }, created: true, md5 });
        }
    }

    /// A new name in `incoming/` for a copy this process makes (`<token>-<n>.partial`).
    fn incoming_file(&self) -> Result<PathBuf, String> {
        static N: AtomicU64 = AtomicU64::new(0);
        let incoming = self.dir.join(INCOMING);
        let token = super::owner::hold(&incoming)?;
        Ok(incoming.join(format!("{token}-{}.partial", N.fetch_add(1, Ordering::Relaxed))))
    }

    /// The import that claimed `item` keeps it (its photo is in the library): it stops staging, with the import's
    /// `batch` and capture date, and is uploaded. Already in the bucket when its record is gone (another process
    /// uploaded it: nothing else removes an original a running import claims). The claim ends.
    pub fn keep(&self, item: &Item, claim: &Claim, batch: &str, captured: Option<String>) -> Kept {
        let kept = (|| {
            let Some(now) = self.item(&item.id) else { return Kept::InBucket };
            if !now.record.staging {
                // (kept already by another import: its record is left as it is; this import's manifest learns of it
                // through its batch)
                return Kept::Waiting(Box::new(now));
            }
            let Ok(Some(_held)) = self.lock_within(&item.id, std::time::Duration::from_secs(60)) else {
                // (can't say so now: with this claim gone it is uploaded anyway)
                return Kept::Waiting(Box::new(now));
            };
            let Some(mut now) = self.item(&item.id) else { return Kept::InBucket };
            if now.record.staging {
                now.record.staging = false;
                now.record.batch = Some(batch.to_string());
                now.record.captured = captured.or(now.record.captured.take());
                if let Err(e) = self.write_record(&item.id, &now.record) {
                    log::warn!("bucket pending: {e}");
                }
            }
            Kept::Waiting(Box::new(now))
        })();
        claim.forget(&item.id);
        kept
    }

    /// The import that claimed `item` doesn't keep it (its photo isn't in the library): removed when it is still
    /// staging and no other import claims it (a crashed one included); kept otherwise (then uploaded once no import
    /// claims it). The claim ends. Whether it was removed.
    pub fn take_back(&self, item: &Item, claim: &Claim) -> bool {
        let removed = (|| {
            if !self.item(&item.id).is_some_and(|i| i.record.staging) {
                return false;
            }
            let Ok(Some(mut held)) = self.lock_within(&item.id, std::time::Duration::from_secs(10)) else { return false };
            let Some(now) = self.item(&item.id).filter(|i| i.record.staging) else { return false };
            if self.claims_on(&item.id, Some(&claim.nonce)).1 {
                return false;
            }
            let _ = std::fs::remove_file(&now.file);
            let _ = std::fs::remove_file(self.record_path(&item.id));
            held.remove = true;
            true
        })();
        claim.forget(&item.id);
        removed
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
        let tmp = self.incoming_file()?;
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

    /// The end of a verified upload, under `lock`: `keep` is handed the file (to put it into the cache of originals; it
    /// may move it), whatever is left of it is deleted, and only then is the record removed.
    pub fn finish(&self, item: &Item, mut lock: ItemLock, keep: impl FnOnce(&Path)) -> Result<(), String> {
        // the record becomes `<id>.done` first: a crash after this leaves a finished original that the next scan puts
        // away, never a record of a file that is gone
        let done = self.done_path(&item.id);
        match std::fs::rename(self.record_path(&item.id), &done) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", self.record_path(&item.id).display())),
        }
        if item.file.is_file() {
            keep(&item.file);
        }
        match std::fs::remove_file(&item.file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // (left with its `.done` marker: the next scan removes it)
            Err(e) => {
                log::warn!("bucket pending: {}: {e}", item.file.display());
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&done);
        lock.remove = true;
        Ok(())
    }

    fn done_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.done"))
    }

    /// Put away what a finish a crash cut short left (`<id>.done`, maybe with its file): its upload was verified.
    fn clean_done(&self, id: &str) {
        let Ok(Some(mut held)) = self.lock(id) else { return };
        let done = self.done_path(id);
        if let Some(r) = std::fs::read(&done).ok().and_then(|b| serde_json::from_slice::<Record>(&b).ok())
            && !r.key.is_empty()
            && !self.record_path(id).exists()
        {
            let _ = std::fs::remove_file(self.data_path(id, &r.key));
        }
        let _ = std::fs::remove_file(&done);
        held.remove = true;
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
            // an original is in the bucket when its upload said so, or when its record is gone: nothing removes the
            // record of an original an import kept before its upload was verified (another process may have done it)
            let done: Option<Vec<DoneRecord>> = record
                .ids
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    std::fs::read(dir.join(format!("done-{id}.json"))).ok().and_then(|b| serde_json::from_slice(&b).ok()).or_else(|| {
                        let gone = !self.record_path(id).exists();
                        gone.then(|| record.files.get(i).cloned().map(|f| DoneRecord { uploaded: true, ..f })).flatten()
                    })
                })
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

    fn key(sha: &str) -> String {
        format!("lib/originals/{}/{sha}.jpg", &sha[..2])
    }

    fn stage(p: &PendingDir, src: &Path, claim: &Claim) -> Staged {
        p.stage(src, record(), key, claim, &AtomicBool::new(false), None).unwrap()
    }

    fn src(tag: &str, bytes: &[u8]) -> PathBuf {
        let f = std::env::temp_dir().join(format!("lc-bucket-pending-src-{tag}-{}.jpg", std::process::id()));
        std::fs::write(&f, bytes).unwrap();
        f
    }

    /// Two imports of the same bytes at once (two processes: two handles on one folder): the one that doesn't add its
    /// photo never removes the original the other's photo needs, and nothing is uploaded until one of them keeps it.
    #[test]
    fn overlapping_imports_never_take_back_what_the_other_keeps() {
        let d = dir("overlap");
        let (a, b) = (PendingDir::open(&d).unwrap(), PendingDir::open(&d).unwrap());
        let f = src("overlap", b"the same bytes");
        let (ca, cb) = (a.claim().unwrap(), b.claim().unwrap());
        let sa = stage(&a, &f, &ca);
        let sb = stage(&b, &f, &cb);
        assert!(sa.created && !sb.created && sa.item.id == sb.item.id);
        assert!(!a.uploadable(&a.item(&sa.item.id).unwrap()), "not while the imports decide");
        // A doesn't add its photo (cancelled, or a duplicate in its library): B still claims it
        assert!(!a.take_back(&sa.item, &ca));
        assert!(sa.item.file.is_file(), "B's photo needs it");
        assert!(!a.uploadable(&a.item(&sa.item.id).unwrap()), "B hasn't said yet");
        // B adds its photo
        assert!(matches!(b.keep(&sb.item, &cb, "b1", None), Kept::Waiting(ref i) if !i.record.staging));
        assert!(a.uploadable(&a.item(&sa.item.id).unwrap()));
        // the other way round: B taking back after A kept leaves it too
        let g = src("overlap2", b"other bytes");
        let (ca, cb) = (a.claim().unwrap(), b.claim().unwrap());
        let (sa, sb) = (stage(&a, &g, &ca), stage(&b, &g, &cb));
        assert!(matches!(a.keep(&sa.item, &ca, "a1", None), Kept::Waiting(_)));
        assert!(!b.take_back(&sb.item, &cb), "kept by A: never removed");
        assert!(sb.item.file.is_file());
        // alone, and not kept: removed
        let h = src("overlap3", b"bytes no one keeps");
        let c = a.claim().unwrap();
        let st = stage(&a, &h, &c);
        assert!(a.take_back(&st.item, &c));
        assert!(!st.item.file.exists() && a.item(&st.item.id).is_none());
        for x in [f, g, h] {
            let _ = std::fs::remove_file(x);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A crashed import's claims count as keeping: its originals aren't removed by another import, and are uploaded.
    /// An import that ends without saying (dropped) keeps its originals too.
    #[test]
    fn a_crashed_or_silent_import_keeps_its_originals() {
        let d = dir("crashed");
        let p = PendingDir::open(&d).unwrap();
        let f = src("crashed", b"bytes of a crashed import");
        let mine = p.claim().unwrap();
        let st = stage(&p, &f, &mine);
        // a claim of an import whose process is gone: its lock file is there, unlocked
        std::fs::create_dir_all(d.join(CLAIMS).join("1-2-0")).unwrap();
        std::fs::write(d.join(CLAIMS).join("1-2-0").join(&st.item.id), b"").unwrap();
        std::fs::write(d.join(CLAIMS).join("1-2-0.lock"), b"").unwrap();
        assert!(!p.take_back(&st.item, &mine), "the crashed import may have added its photo");
        assert!(st.item.file.is_file());
        p.settle_crashed_claims();
        assert!(!p.item(&st.item.id).unwrap().record.staging, "uploaded: when in doubt, kept");
        assert!(!d.join(CLAIMS).join("1-2-0").exists());
        // dropped with a claim left
        let g = src("silent", b"bytes of a silent import");
        let c = p.claim().unwrap();
        let st = stage(&p, &g, &c);
        drop(c);
        assert!(p.uploadable(&p.item(&st.item.id).unwrap()) && !p.item(&st.item.id).unwrap().record.staging);
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_file(g);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An original another process uploaded and finished while an import still claimed it isn't brought back as a
    /// record of nothing; the import's manifest counts it as in the bucket.
    #[test]
    fn an_original_finished_elsewhere_isnt_brought_back() {
        let d = dir("elsewhere");
        let (a, b) = (PendingDir::open(&d).unwrap(), PendingDir::open(&d).unwrap());
        let f = src("elsewhere", b"uploaded by the other one");
        let (cx, ca) = (b.claim().unwrap(), a.claim().unwrap());
        let sx = stage(&b, &f, &cx);
        assert!(matches!(b.keep(&sx.item, &cx, "x", None), Kept::Waiting(_)));
        let sa = stage(&a, &f, &ca);
        assert!(!sa.created);
        let batch = BatchRecord {
            reference: "main".into(),
            ids: vec![sa.item.id.clone()],
            files: vec![DoneRecord { key: sa.item.record.key.clone(), size: 14, ..DoneRecord::default() }],
            ..BatchRecord::default()
        };
        a.write_batch("a1", &batch).unwrap();
        assert!(a.complete_batches().iter().all(|(id, ..)| id != "a1"), "waiting still");
        // the other handle uploads it and finishes
        let held = b.lock(&sx.item.id).unwrap().unwrap();
        b.finish(&b.item(&sx.item.id).unwrap(), held, |_| {}).unwrap();
        assert_eq!(a.keep(&sa.item, &ca, "a1", None), Kept::InBucket);
        assert!(a.item(&sa.item.id).is_none() && !d.join(format!("{}.json", sa.item.id)).exists(), "no record of nothing");
        assert!(a.scan().unwrap().missing.is_empty());
        let done = a.complete_batches();
        assert!(done.iter().any(|(id, _, files)| id == "a1" && files.len() == 1), "its manifest is due: {done:?}");
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A finish a crash cut short leaves no record of a file that is gone: the next scan puts the rest away.
    #[test]
    fn a_finish_cut_short_is_put_away() {
        let d = dir("done");
        let p = PendingDir::open(&d).unwrap();
        let f = src("done", b"verified upload");
        let c = p.claim().unwrap();
        let st = stage(&p, &f, &c);
        p.keep(&st.item, &c, "b", None);
        // the record became `.done`, then the process died before the file went
        std::fs::rename(d.join(format!("{}.json", st.item.id)), d.join(format!("{}.done", st.item.id))).unwrap();
        let scan = p.scan().unwrap();
        assert!(scan.items.is_empty() && scan.missing.is_empty() && scan.orphans == 0, "{scan:?}");
        assert!(!st.item.file.exists() && !d.join(format!("{}.done", st.item.id)).exists());
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A folder that can't be read is an error, never "nothing waits".
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cant_be_read_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("unreadable");
        let p = PendingDir::open(&d).unwrap();
        let f = src("unreadable", b"waiting");
        let c = p.claim().unwrap();
        let st = stage(&p, &f, &c);
        p.keep(&st.item, &c, "b", None);
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = p.scan();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err(), "{r:?}");
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A copy in progress is its running process's: never removed by another process opening the folder, however
    /// old; one whose process is gone is.
    #[test]
    fn a_copy_in_progress_is_never_removed() {
        let d = dir("incoming");
        let p = PendingDir::open(&d).unwrap();
        let c = p.claim().unwrap();
        let f = src("incoming", b"x");
        stage(&p, &f, &c);
        let mine = p.incoming_file().unwrap();
        std::fs::write(&mine, b"half").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options().write(true).open(&mine).unwrap().set_modified(old).unwrap();
        let gone = d.join(INCOMING).join("1-2-0.partial");
        std::fs::write(&gone, b"half").unwrap();
        std::fs::write(d.join(INCOMING).join("1-2.owner"), b"").unwrap();
        // an upload's temporary manifest left by a crash (named by no owner): removed once old
        let manifest = p.work_dir().unwrap().join("lightcraft-manifest-9-abc.json.partial");
        std::fs::write(&manifest, b"{}").unwrap();
        std::fs::File::options().write(true).open(&manifest).unwrap().set_modified(old).unwrap();
        PendingDir::open(&d).unwrap();
        assert!(mine.exists(), "a running process's copy, however old");
        assert!(!gone.exists(), "a gone process's copy");
        assert!(!manifest.exists(), "a crashed upload's manifest");
        // the owner file of a process that ended with nothing left behind goes too; a running one's stays
        let ended = d.join(INCOMING).join("5-6.owner");
        std::fs::write(&ended, b"").unwrap();
        PendingDir::open(&d).unwrap();
        assert!(!ended.exists());
        assert!(d.join(INCOMING).join(format!("{}.owner", super::super::owner::token())).exists());
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A folder of waiting originals that was made here and is gone now (its drive unmounted, wherever it mounts) is
    /// never made afresh: staging into it and reading it are errors, until it is back.
    #[test]
    fn a_folder_made_here_and_gone_is_never_made_again() {
        let base = dir("made");
        std::fs::create_dir_all(&base).unwrap();
        let d = base.join("drive").join("pending");
        let list = Some(base.join(MADE_LIST));
        let p = PendingDir::open(&d).unwrap().remembered_in(list.clone());
        let c = p.claim().unwrap();
        let f = src("made", b"only copy");
        stage(&p, &f, &c);
        drop(c);
        // the drive goes (its mount point stays, as an empty folder on the system disk)
        let away = base.join("unplugged");
        std::fs::rename(base.join("drive"), &away).unwrap();
        std::fs::create_dir_all(base.join("drive")).unwrap();
        let q = PendingDir::open(&d).unwrap().remembered_in(list.clone());
        assert!(q.claim().is_err_and(|e| e.contains("drive connected")), "never made afresh");
        assert!(!d.exists());
        assert!(q.scan().is_err(), "can't be read: never \"nothing waits\"");
        // back: as it was
        std::fs::remove_dir(base.join("drive")).unwrap();
        std::fs::rename(&away, base.join("drive")).unwrap();
        let back = PendingDir::open(&d).unwrap().remembered_in(list);
        assert_eq!(back.scan().unwrap().items.len(), 1);
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A lock file removed by a holder that finished, while another process had it open, gives no second holder.
    #[test]
    fn a_removed_lock_file_gives_no_second_holder() {
        let d = dir("lockfile");
        let p = PendingDir::open(&d).unwrap();
        p.ensure().unwrap();
        let id = "e".repeat(64);
        let path = d.join(format!("{id}.lock"));
        // (as a process that opened the lock file just before its holder removed it)
        let stale = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let held = p.lock(&id).unwrap().unwrap();
        assert!(stale.try_lock().is_ok(), "the removed file can be locked");
        assert!(super::super::owner::same_file(held_file(&held), &path) && !super::super::owner::same_file(&stale, &path));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn held_file(l: &ItemLock) -> &std::fs::File {
        &l.file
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
        assert!(p.scan().unwrap().items.is_empty());
        let src = std::env::temp_dir().join(format!("lc-bucket-pending-lazy-src-{}.jpg", std::process::id()));
        std::fs::write(&src, b"bytes").unwrap();
        let c = p.claim().unwrap();
        assert!(d.join(MARKER).is_file(), "made, with its marker, by the first import");
        stage(&p, &src, &c);
        assert_eq!(p.scan().unwrap().items.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn what_a_crash_leaves_is_kept_and_reported() {
        let root = dir("crash");
        let p = PendingDir::open(&root).unwrap();
        let src = root.parent().unwrap().join(format!("lc-pending-src-{}", std::process::id()));
        std::fs::write(&src, b"original bytes").unwrap();
        let c = p.claim().unwrap();
        let st = stage(&p, &src, &c);
        assert!(st.created && st.item.file.is_file());
        assert!(!stage(&p, &src, &c).created);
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
        let scan = p.scan().unwrap();
        assert_eq!(scan.items.len(), 1);
        assert_eq!((scan.orphans, scan.missing.len(), scan.unreadable), (1, 1, 1), "{scan:?}");
        assert!(root.join(format!("{}.arw", "b".repeat(64))).is_file(), "an orphan is never removed");
        assert_eq!(std::fs::read(root.join(format!("{}.json", "d".repeat(64)))).unwrap(), b"{");
        assert!(!stale.exists());
        // one holder at a time (another process, or another worker)
        let held = p.lock(&st.item.id).unwrap().unwrap();
        assert!(p.lock(&st.item.id).unwrap().is_none());
        assert!(!p.take_back(&st.item, &c), "a held original isn't taken back");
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

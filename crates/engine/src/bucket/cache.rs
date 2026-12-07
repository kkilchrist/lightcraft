//! The local cache of originals: a folder per machine (default `<cache_dir>/bucket-originals`) holding downloaded
//! originals as `<reference>/<2 hex>/<sha256 of key>.<ext>`, with an in-memory index of what is there and an
//! `index.json` of keys, sizes, last uses and pins, written atomically.
//!
//! Downloads land as `*.partial` and are renamed when complete, so a partial file never counts as cached; the ones a
//! crash left are removed when the folder is loaded.
//!
//! The folder is chosen per machine ([`super::cache_root`]), never by a library. Nothing outside the cache's own
//! layout is ever removed: only `<root>/<reference id>/<2 hex>/<64 hex>.<ext>` (and the same with `.partial`), regular
//! files at exactly that depth, never through a symbolic link, and only in a folder that carries [`MARKER`] (written
//! when the app made the folder its cache). A folder that has files but no marker is refused, not cleaned. After each download the least recently used files go until the
//! cache is under its limit, except pinned files (an original waiting for its upload), files a load holds open
//! ([`Cache::lease`]) and the file just downloaded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Location, valid_ref_id};

/// The file that marks a folder as a cache of originals this app made: only such a folder is ever cleaned.
pub(crate) const MARKER: &str = ".lightcraft-bucket-cache";

/// Why a cached original must stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Pin {
    /// The only copy of an original the uploader has not put in the bucket yet. Never evicted.
    PendingUpload,
}

/// Where an original waiting for its upload must go: the bucket it was imported for, as the credentials profile on
/// this computer resolved it then (provider name, endpoint as [`super::object_store::normal_endpoint`] compares it,
/// bucket). Kept in the pin itself so it survives without the upload queue's own file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Destination {
    pub provider: String,
    pub endpoint: String,
    pub bucket: String,
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bucket '{}' at {}", self.provider, self.bucket, self.endpoint)
    }
}

/// One cached original.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    pub reference: String,
    pub key: String,
    pub size: u64,
    /// The ETag of the object version the file holds (empty when not known).
    #[serde(default)]
    pub etag: String,
    /// Milliseconds since 1970 of the last use (not the file's time: reading a file doesn't change that everywhere).
    #[serde(default)]
    pub last_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<Pin>,
    /// With [`Pin::PendingUpload`]: the bucket the upload must go to (`None` in an index written before it was kept:
    /// such an upload doesn't start until a destination is confirmed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<Destination>,
}

#[derive(Default, Serialize, Deserialize)]
struct IndexFile {
    version: u32,
    entries: Vec<Entry>,
}

/// The index file's name in the cache folder.
pub(crate) const INDEX: &str = "index.json";

/// The default limit, in MB.
pub const DEFAULT_LIMIT_MB: u64 = 20_000;

#[derive(Default)]
pub(crate) struct Cache {
    /// `None`: no folder (no cache dir known, or the one asked for was refused): nothing is cached, every load is remote.
    dir: Option<PathBuf>,
    /// Why the folder asked for is not in use ([`Cache::open`]).
    error: Option<String>,
    limit: u64,
    /// By catalog path (`bucket://…`).
    entries: HashMap<String, Entry>,
    /// Loads holding a cached file open, by catalog path.
    leases: HashMap<String, usize>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The cache file's extension for `key`: its own, lower case, when it is a short plain one (formats are told by it).
fn safe_ext(l: &Location) -> String {
    let e = l.extension();
    if (1..=8).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric()) { e } else { "bin".into() }
}

impl Cache {
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    pub fn set_limit(&mut self, bytes: u64) {
        self.limit = bytes;
    }

    /// Why the cache folder asked for is not in use, if it isn't.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Use `dir` (created and marked when it doesn't exist or is empty): its index is read, files it lists that are
    /// gone or of another size are forgotten, and partial downloads are removed. Nothing changes when it is the
    /// folder in use. A folder that has files but no [`MARKER`] (not a cache this app made), or that is a symbolic
    /// link, is refused: nothing is cached and the reason is kept ([`Cache::error`]).
    pub fn open(&mut self, dir: PathBuf) {
        if self.dir.as_deref() == Some(dir.as_path()) {
            return;
        }
        self.entries.clear();
        self.leases.clear();
        self.dir = None;
        self.error = None;
        if let Err(e) = claim(&dir) {
            log::warn!("bucket cache: {e}");
            self.error = Some(e);
            return;
        }
        let listed: IndexFile = match std::fs::read(dir.join(INDEX)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                log::warn!("bucket cache {}: {INDEX} is unreadable ({e}); starting empty", dir.display());
                IndexFile::default()
            }),
            Err(_) => IndexFile::default(),
        };
        remove_partials(&dir);
        for e in listed.entries {
            // (an entry naming no valid reference has no file in the layout: forgotten)
            if !valid_ref_id(&e.reference) || e.key.is_empty() {
                continue;
            }
            let l = Location::new(&e.reference, &e.key);
            let Some(file) = file_in(&dir, &l) else { continue };
            if regular_file(&file).is_some_and(|len| len == e.size) {
                self.entries.insert(l.to_path(), e);
            }
        }
        self.dir = Some(dir);
        self.save();
    }

    /// Where `l`'s original is (or goes) in the cache.
    pub fn file_for(&self, l: &Location) -> Option<PathBuf> {
        self.dir.as_deref().and_then(|d| file_in(d, l))
    }

    pub fn get(&self, path: &str) -> Option<&Entry> {
        self.entries.get(path)
    }

    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    /// Mark `path` used now; its file, when cached.
    pub fn touch(&mut self, path: &str) -> Option<PathBuf> {
        let e = self.entries.get_mut(path)?;
        e.last_used = now_ms();
        let l = Location::new(&e.reference, &e.key);
        self.file_for(&l)
    }

    /// Record a completed download (its file is in place).
    pub fn insert(&mut self, l: &Location, size: u64, etag: &str) {
        let (pin, destination) = self.entries.get(&l.to_path()).map(|e| (e.pin, e.destination.clone())).unwrap_or_default();
        let e = Entry { reference: l.reference.clone(), key: l.key.clone(), size, etag: etag.to_string(), last_used: now_ms(), pin, destination };
        self.entries.insert(l.to_path(), e);
    }

    pub fn lease(&mut self, path: &str) {
        *self.leases.entry(path.to_string()).or_default() += 1;
    }

    pub fn release(&mut self, path: &str) {
        if let Some(n) = self.leases.get_mut(path) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.leases.remove(path);
            }
        }
    }

    pub fn set_pin(&mut self, path: &str, pin: Option<Pin>) -> bool {
        match self.entries.get_mut(path) {
            Some(e) => {
                e.pin = pin;
                if pin.is_none() {
                    e.destination = None;
                }
                true
            }
            None => false,
        }
    }

    /// Record where `path`'s pending upload must go.
    pub fn set_destination(&mut self, path: &str, destination: Option<Destination>) -> bool {
        match self.entries.get_mut(path) {
            Some(e) => {
                e.destination = destination;
                true
            }
            None => false,
        }
    }

    /// Bytes the cached originals take.
    pub fn used(&self) -> u64 {
        self.entries.values().map(|e| e.size).sum()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The cached originals, by catalog path.
    pub fn entries(&self) -> impl Iterator<Item = (&String, &Entry)> {
        self.entries.iter()
    }

    /// Remove `path`'s file unless it is pinned or held open: `Some(bytes freed)` when it went.
    pub fn remove(&mut self, path: &str) -> Option<u64> {
        let e = self.entries.get(path)?;
        if e.pin.is_some() || self.leases.contains_key(path) {
            return None;
        }
        let l = Location::new(&e.reference, &e.key);
        let file = self.file_for(&l)?;
        // only a regular file of the layout itself (never a link put in its place); one that isn't there is forgotten
        match std::fs::symlink_metadata(&file) {
            Ok(m) if m.file_type().is_file() => {}
            Ok(_) => {
                log::warn!("bucket cache: {} isn't a plain file; left alone", file.display());
                return None;
            }
            Err(_) => return self.entries.remove(path).map(|e| e.size),
        }
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                log::warn!("bucket cache: can't remove {}: {e}", file.display());
                return None;
            }
        }
        self.entries.remove(path).map(|e| e.size)
    }

    /// Remove the least recently used files until the cache is under its limit, never `keep`, a pinned file or one
    /// held open. The catalog paths removed.
    pub fn evict_to_limit(&mut self, keep: &str) -> Vec<String> {
        let mut gone = Vec::new();
        if self.used() <= self.limit {
            return gone;
        }
        let mut order: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(p, e)| p.as_str() != keep && e.pin.is_none() && !self.leases.contains_key(p.as_str()))
            .map(|(p, e)| (e.last_used, p.clone()))
            .collect();
        order.sort();
        for (_, p) in order {
            if self.used() <= self.limit {
                break;
            }
            if self.remove(&p).is_some() {
                gone.push(p);
            }
        }
        gone
    }

    /// Write `index.json` (atomically). A failure is logged: the files stay, and the next write includes them.
    pub fn save(&self) {
        let Some(dir) = &self.dir else { return };
        let mut entries: Vec<Entry> = self.entries.values().cloned().collect();
        entries.sort_by(|a, b| (&a.reference, &a.key).cmp(&(&b.reference, &b.key)));
        let bytes = serde_json::to_vec_pretty(&IndexFile { version: 1, entries }).unwrap_or_default();
        if let Err(e) = lightcraft_catalog::safe_file::write_atomic(&dir.join(INDEX), &bytes) {
            log::warn!("bucket cache {}: can't write {INDEX}: {e}", dir.display());
        }
    }
}

/// `dir/<reference>/<2 hex>/<sha256 of key>.<ext>`: the name comes from the key's hash, never from the key, and a
/// reference id that isn't a valid one has none.
fn file_in(dir: &Path, l: &Location) -> Option<PathBuf> {
    if !valid_ref_id(&l.reference) {
        return None;
    }
    let hash = lightcraft_bucket::sigv4::sha256_hex(l.key.as_bytes());
    let shard = hash.get(..2)?;
    Some(dir.join(&l.reference).join(shard).join(format!("{hash}.{}", safe_ext(l))))
}

/// The length of `path` when it is a regular file (not a link, not a folder).
fn regular_file(path: &Path) -> Option<u64> {
    std::fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()).map(|m| m.len())
}

/// Make `dir` a cache folder, or say why it can't be one: created (with [`MARKER`]) when missing, marked when empty,
/// accepted when marked; refused when it is a link, not a folder, or a folder of other files.
fn claim(dir: &Path) -> Result<(), String> {
    let shown = dir.display();
    if !dir.is_absolute() {
        return Err(format!("{shown}: the cache of originals needs an absolute folder"));
    }
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir).map_err(|e| format!("{shown}: {e}"))?;
        }
        Err(e) => return Err(format!("{shown}: {e}")),
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!("{shown} is a symbolic link: choose the folder it points to as the cache of originals"));
        }
        Ok(m) if !m.is_dir() => return Err(format!("{shown} isn't a folder")),
        Ok(_) => {}
    }
    let marker = dir.join(MARKER);
    if regular_file(&marker).is_some() {
        return Ok(());
    }
    let empty = std::fs::read_dir(dir).map_err(|e| format!("{shown}: {e}"))?.next().is_none();
    if !empty {
        return Err(format!("{shown} isn't empty and isn't a cache of originals LightCraft made (no {MARKER} in it): choose an empty or new folder"));
    }
    std::fs::write(&marker, b"LightCraft keeps downloaded originals from buckets in this folder.\n").map_err(|e| format!("{shown}: {e}"))
}

/// Whether `name` is a cache file's name, `<64 hex>.<ext>` (with `.partial` after it when `partial`).
fn layout_name(name: &str, partial: bool) -> bool {
    let name = if partial {
        match name.strip_suffix(".partial") {
            Some(n) => n,
            None => return false,
        }
    } else {
        name
    };
    let Some((hash, ext)) = name.split_once('.') else { return false };
    hash.len() == 64
        && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && (1..=8).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Remove the partial downloads a crash left: `<reference id>/<2 hex>/<64 hex>.<ext>.partial` regular files at exactly
/// that depth, nothing else, never through a link.
fn remove_partials(dir: &Path) {
    let is_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir());
    let Ok(refs) = std::fs::read_dir(dir) else { return };
    for r in refs.flatten() {
        let rp = r.path();
        if !r.file_name().to_str().is_some_and(valid_ref_id) || !is_dir(&rp) {
            continue;
        }
        let Ok(shards) = std::fs::read_dir(&rp) else { continue };
        for sh in shards.flatten() {
            let sp = sh.path();
            let shard_ok = sh.file_name().to_str().is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_hexdigit()));
            if !shard_ok || !is_dir(&sp) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&sp) else { continue };
            for f in files.flatten() {
                let fp = f.path();
                if f.file_name().to_str().is_some_and(|n| layout_name(n, true)) && regular_file(&fp).is_some() {
                    let _ = std::fs::remove_file(&fp);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-bucket-cache-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A folder of someone's files is never cleaned or used as the cache; only the cache's own partial downloads are
    /// removed from a cache folder, never a file outside the layout, nor one a link leads to.
    #[test]
    fn only_the_caches_own_files_are_ever_removed() {
        let other = dir("other");
        std::fs::create_dir_all(other.join("main/ab")).unwrap();
        let theirs = other.join("main/ab/thesis.docx.partial");
        std::fs::write(&theirs, b"precious").unwrap();
        let mut c = Cache::default();
        c.open(other.clone());
        assert!(c.dir().is_none(), "a folder of other files is not a cache");
        assert!(c.error().is_some_and(|e| e.contains("isn't empty")), "{:?}", c.error());
        assert!(theirs.exists(), "and nothing in it was removed");

        let root = dir("own");
        let mut c = Cache::default();
        c.open(root.clone());
        assert!(c.error().is_none(), "{:?}", c.error());
        assert!(root.join(MARKER).is_file(), "a new folder is marked");
        let hash = "a".repeat(64);
        let shard = root.join("main/aa");
        std::fs::create_dir_all(&shard).unwrap();
        let partial = shard.join(format!("{hash}.arw.partial"));
        std::fs::write(&partial, b"half").unwrap();
        let stray = [root.join("notes.partial"), shard.join("readme.partial"), root.join("Bad_Ref/aa").join(format!("{hash}.arw.partial"))];
        for f in &stray {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, b"keep").unwrap();
        }
        // a link in the layout's place, to a file outside the cache
        let outside = dir("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("victim.partial");
        std::fs::write(&target, b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, shard.join(format!("{}.jpg.partial", "b".repeat(64)))).unwrap();

        let mut again = Cache::default();
        again.open(root.clone());
        assert!(!partial.exists(), "the cache's own partial download is removed");
        assert!(stray.iter().all(|f| f.exists()), "files outside the layout stay");
        assert!(target.exists(), "a link is never followed");
        for d in [other, root, outside] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// An index entry with a reference id that isn't valid (`..`, a path) is ignored: it names no file in the cache.
    #[test]
    fn index_entries_cant_point_outside_the_cache() {
        let root = dir("index");
        let mut c = Cache::default();
        c.open(root.clone());
        let entry = |reference: &str| Entry {
            reference: reference.into(),
            key: "k.jpg".into(),
            size: 4,
            etag: String::new(),
            last_used: 0,
            pin: None,
            destination: None,
        };
        let index = IndexFile { version: 1, entries: vec![entry(".."), entry("/etc"), entry("a/../../b")] };
        std::fs::write(root.join(INDEX), serde_json::to_vec(&index).unwrap()).unwrap();
        let mut c = Cache::default();
        c.open(root.clone());
        assert_eq!(c.len(), 0);
        assert!(file_in(&root, &Location::new("..", "k.jpg")).is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}

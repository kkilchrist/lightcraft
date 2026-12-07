//! The local cache of originals: a folder per machine (default `<cache_dir>/bucket-originals`) holding downloaded
//! originals as `<reference>/<2 hex>/<sha256 of key>.<ext>`, with an in-memory index of what is there and an
//! `index.json` of keys, sizes, last uses and pins, written atomically.
//!
//! Downloads land as `*.partial` and are renamed when complete, so a partial file never counts as cached; the ones a
//! crash left are removed when the folder is loaded. After each download the least recently used files go until the
//! cache is under its limit, except pinned files (an original waiting for its upload), files a load holds open
//! ([`Cache::lease`]) and the file just downloaded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Location;

/// Why a cached original must stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Pin {
    /// The only copy of an original the uploader has not put in the bucket yet. Never evicted.
    PendingUpload,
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
    /// `None`: no folder (no cache dir known): nothing is cached, every load is remote.
    dir: Option<PathBuf>,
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

    /// Use `dir` (created when needed): its index is read, files it lists that are gone or of another size are
    /// forgotten, and partial downloads are removed. Nothing changes when it is the folder in use.
    pub fn open(&mut self, dir: PathBuf) {
        if self.dir.as_deref() == Some(dir.as_path()) {
            return;
        }
        self.entries.clear();
        self.leases.clear();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log::warn!("bucket cache {}: {e}", dir.display());
        }
        let listed: IndexFile = match std::fs::read(dir.join(INDEX)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                log::warn!("bucket cache {}: {INDEX} is unreadable ({e}); starting empty", dir.display());
                IndexFile::default()
            }),
            Err(_) => IndexFile::default(),
        };
        remove_partials(&dir, 0);
        for e in listed.entries {
            let l = Location::new(&e.reference, &e.key);
            let file = file_in(&dir, &l);
            if std::fs::metadata(&file).is_ok_and(|m| m.is_file() && m.len() == e.size) {
                self.entries.insert(l.to_path(), e);
            }
        }
        self.dir = Some(dir);
        self.save();
    }

    /// Where `l`'s original is (or goes) in the cache.
    pub fn file_for(&self, l: &Location) -> Option<PathBuf> {
        self.dir.as_deref().map(|d| file_in(d, l))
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
        let pin = self.entries.get(&l.to_path()).and_then(|e| e.pin);
        let e = Entry { reference: l.reference.clone(), key: l.key.clone(), size, etag: etag.to_string(), last_used: now_ms(), pin };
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

/// `dir/<reference>/<2 hex>/<sha256 of key>.<ext>`.
fn file_in(dir: &Path, l: &Location) -> PathBuf {
    let hash = lightcraft_bucket::sigv4::sha256_hex(l.key.as_bytes());
    let shard = hash.get(..2).unwrap_or("00");
    dir.join(&l.reference).join(shard).join(format!("{hash}.{}", safe_ext(l)))
}

/// Remove `*.partial` files (downloads a crash cut short) up to two folders down.
fn remove_partials(dir: &Path, depth: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() && depth < 2 {
            remove_partials(&p, depth + 1);
        } else if t.is_file() && p.extension().is_some_and(|x| x == "partial") {
            let _ = std::fs::remove_file(&p);
        }
    }
}

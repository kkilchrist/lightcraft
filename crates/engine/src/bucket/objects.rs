//! The object index kept on this computer: what is known of the objects in each bucket reference (size, ETag, when
//! it was modified), so a session that starts later reads a photo's ranges without asking for its size first.
//!
//! It is `objects.json` in the folder of the cache of originals, never in a library: per reference id, the bucket the
//! reference named when the entries were learned and the entries by key. It is only ever a hint. A ranged read sends
//! `If-Match` with the ETag kept here, so an entry that is out of date fails that read, is dropped, and is asked for
//! afresh ([`super::BucketStore`]). A file that is missing or doesn't read is an empty index.
//!
//! Two processes may share the folder: a write reads the file again under `index.lock` (the cache index's lock) and
//! merges, the entry seen last winning, then replaces the file atomically. At most [`MAX_ENTRIES`] entries are kept,
//! the ones seen longest ago dropped first.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::location::BucketRef;

/// The index's file in the cache folder.
pub const FILE: &str = "objects.json";

/// The most entries kept, over all references.
pub const MAX_ENTRIES: usize = 200_000;

/// The least time between two writes that nothing forces.
const WRITE_EVERY: Duration = Duration::from_secs(5);

const VERSION: u32 = 1;

/// What is kept of one object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rec {
    pub size: u64,
    pub etag: String,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
    /// When the bucket last said so (Unix seconds).
    pub seen: u64,
    /// The object's SHA-256 (lower-case hex) as the bucket holds it, who says so (`provider`, `metadata`, `name`),
    /// and whether it is known to be the content: the provider's always is, a writer's word once a download of the
    /// whole object was hashed and agreed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_source: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sha256_verified: bool,
    /// Why no SHA-256 is kept although the bucket says one: for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_warning: Option<String>,
    /// A SHA-256 the object's metadata or name gave that a download showed not to be its content: not taken again
    /// for this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256_refuted: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Section {
    /// The bucket the reference named when these were learned ([`destination_of`]).
    #[serde(default)]
    destination: String,
    #[serde(default)]
    objects: BTreeMap<String, Rec>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    references: BTreeMap<String, Section>,
}

/// The bucket reference `r` names, as the index compares it: entries learned for another one are not used.
pub fn destination_of(r: &BucketRef) -> String {
    format!("{}|{}|{}", r.provider, r.endpoint.as_deref().unwrap_or(""), r.bucket)
}

pub fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A change not written yet.
#[derive(Clone)]
enum Change {
    Put(Rec),
    /// Dropped at this time (Unix seconds).
    Removed(u64),
}

/// The index in memory, and what it hasn't written.
#[derive(Default)]
pub struct ObjectIndex {
    dir: Option<PathBuf>,
    sections: BTreeMap<String, Section>,
    /// By reference id and key, with the reference's destination.
    changed: HashMap<(String, String), (String, Change)>,
    written: Option<Instant>,
}

fn read(dir: &Path) -> BTreeMap<String, Section> {
    let Ok(bytes) = std::fs::read(dir.join(FILE)) else { return BTreeMap::new() };
    match serde_json::from_slice::<IndexFile>(&bytes) {
        Ok(f) if f.version == VERSION => f.references,
        Ok(f) => {
            log::warn!("bucket cache {}: {FILE} is version {} (not {VERSION}): started empty", dir.display(), f.version);
            BTreeMap::new()
        }
        Err(e) => {
            log::warn!("bucket cache {}: {FILE} didn't read ({e}): started empty", dir.display());
            BTreeMap::new()
        }
    }
}

fn apply(sections: &mut BTreeMap<String, Section>, reference: &str, key: &str, destination: &str, change: &Change) {
    let section = sections.entry(reference.to_string()).or_default();
    if section.destination != destination {
        // (the reference names another bucket now: what was learned of the old one is of no use)
        section.objects.clear();
        section.destination = destination.to_string();
    }
    match change {
        Change::Put(rec) => {
            if section.objects.get(key).is_none_or(|have| have.seen <= rec.seen) {
                section.objects.insert(key.to_string(), rec.clone());
            }
        }
        Change::Removed(at) => {
            if section.objects.get(key).is_some_and(|have| have.seen <= *at) {
                section.objects.remove(key);
            }
        }
    }
}

/// Drop the entries seen longest ago until at most `max` are left.
fn cap(sections: &mut BTreeMap<String, Section>, max: usize) {
    let total: usize = sections.values().map(|s| s.objects.len()).sum();
    if total <= max {
        return;
    }
    let mut all: Vec<(u64, String, String)> =
        sections.iter().flat_map(|(r, s)| s.objects.iter().map(move |(k, rec)| (rec.seen, r.clone(), k.clone()))).collect();
    all.sort();
    for (_, r, k) in all.into_iter().take(total - max) {
        if let Some(s) = sections.get_mut(&r) {
            s.objects.remove(&k);
        }
    }
    sections.retain(|_, s| !s.objects.is_empty());
}

impl ObjectIndex {
    /// Use the index in cache folder `dir`: read now (an index that is missing or doesn't read is empty).
    pub fn open(&mut self, dir: &Path) {
        if self.dir.as_deref() == Some(dir) {
            return;
        }
        self.dir = Some(dir.to_path_buf());
        self.sections = read(dir);
        self.changed.clear();
        self.written = None;
    }

    /// What is kept of `key` in reference `r`.
    pub fn get(&self, r: &BucketRef, key: &str) -> Option<Rec> {
        self.sections.get(&r.id).filter(|s| s.destination == destination_of(r))?.objects.get(key).cloned()
    }

    /// The bucket said this of `key` now. (An object with no ETag is not kept: nothing could tell it changed.)
    pub fn put(&mut self, r: &BucketRef, key: &str, rec: Rec) {
        if rec.etag.is_empty() || self.dir.is_none() {
            return;
        }
        let rec = Rec { seen: now_s(), ..rec };
        let destination = destination_of(r);
        // (a listing says again what is known: not a change to write unless something differs)
        let same = self.get(r, key).is_some_and(|have| Rec { seen: rec.seen, ..have } == rec);
        let change = Change::Put(rec);
        apply(&mut self.sections, &r.id, key, &destination, &change);
        if !same {
            self.changed.insert((r.id.clone(), key.to_string()), (destination, change));
        }
    }

    /// What was kept of `key` no longer holds (the object changed or is gone).
    pub fn remove(&mut self, r: &BucketRef, key: &str) {
        if self.dir.is_none() {
            return;
        }
        let destination = destination_of(r);
        let change = Change::Removed(now_s());
        let had = self.get(r, key).is_some();
        apply(&mut self.sections, &r.id, key, &destination, &change);
        if had || self.changed.contains_key(&(r.id.clone(), key.to_string())) {
            self.changed.insert((r.id.clone(), key.to_string()), (destination, change));
        }
    }

    /// Whether there is something to write and the last write was long enough ago.
    pub fn due(&self) -> bool {
        !self.changed.is_empty() && self.written.is_none_or(|t| t.elapsed() >= WRITE_EVERY)
    }

    /// What a write takes, now: run it ([`WritePlan::run`]) without holding the index, then hand the result back
    /// ([`Self::end_write`]). `None` when nothing changed.
    pub fn begin_write(&mut self) -> Option<WritePlan> {
        if self.changed.is_empty() {
            return None;
        }
        self.written = Some(Instant::now());
        Some(WritePlan { dir: self.dir.clone()?, changes: std::mem::take(&mut self.changed), max: MAX_ENTRIES })
    }

    /// Take in what a write found on disk (another process's entries); changes it couldn't write wait for the next.
    pub fn end_write(&mut self, done: WriteDone) {
        if self.dir.as_deref() != Some(done.dir.as_path()) {
            return;
        }
        match done.merged {
            Some(merged) => {
                self.sections = merged;
                // (what was learned while the file was being written)
                for ((reference, key), (destination, change)) in &self.changed {
                    apply(&mut self.sections, reference, key, destination, change);
                }
            }
            None => {
                for (at, change) in done.changes {
                    self.changed.entry(at).or_insert(change);
                }
            }
        }
    }
}

/// An index write taken from the index ([`ObjectIndex::begin_write`]).
pub struct WritePlan {
    dir: PathBuf,
    changes: HashMap<(String, String), (String, Change)>,
    max: usize,
}

/// What an index write did ([`ObjectIndex::end_write`]).
pub struct WriteDone {
    dir: PathBuf,
    /// The index as written; `None` when it couldn't be.
    merged: Option<BTreeMap<String, Section>>,
    changes: HashMap<(String, String), (String, Change)>,
}

impl WritePlan {
    /// The file work: under `index.lock`, read the index on disk, merge the changes into it, write it atomically.
    pub fn run(self) -> WriteDone {
        let WritePlan { dir, changes, max } = self;
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("index.lock"));
        let held = lock.as_ref().ok().filter(|f| f.lock().is_ok());
        let mut sections = read(&dir);
        for ((reference, key), (destination, change)) in &changes {
            apply(&mut sections, reference, key, destination, change);
        }
        cap(&mut sections, max);
        let wrote = serde_json::to_vec(&IndexFile { version: VERSION, references: sections.clone() })
            .map_err(|e| e.to_string())
            .and_then(|bytes| lightcraft_catalog::safe_file::write_atomic(&dir.join(FILE), &bytes).map_err(|e| e.to_string()));
        if let Some(f) = held {
            let _ = f.unlock();
        }
        match wrote {
            Ok(()) => WriteDone { dir, merged: Some(sections), changes: HashMap::new() },
            Err(e) => {
                log::warn!("bucket cache {}: can't write {FILE}: {e}", dir.display());
                WriteDone { dir, merged: None, changes }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference() -> BucketRef {
        BucketRef { id: "main".into(), provider: "s3".into(), bucket: "photos-1".into(), read_profile: "test".into(), ..Default::default() }
    }

    fn rec(size: u64, etag: &str, modified: Option<i64>) -> Rec {
        Rec {
            size,
            etag: etag.into(),
            modified,
            seen: 0,
            sha256: None,
            sha256_source: None,
            sha256_verified: false,
            sha256_warning: None,
            sha256_refuted: None,
        }
    }

    fn write(index: &mut ObjectIndex) {
        if let Some(plan) = index.begin_write() {
            let done = plan.run();
            index.end_write(done);
        }
    }

    /// Two processes with one cache folder keep each other's entries; a file that doesn't read is an empty index,
    /// written over by the next write; entries learned for another bucket under the same reference id aren't used;
    /// past the limit the entries seen longest ago go.
    #[test]
    fn the_index_merges_survives_a_bad_file_and_stays_bounded() {
        let dir = crate::tests_xmp::temp_dir("bucket-objects");
        std::fs::create_dir_all(&dir).unwrap();
        let r = reference();
        let (mut a, mut b) = (ObjectIndex::default(), ObjectIndex::default());
        a.open(&dir);
        b.open(&dir);
        a.put(&r, "a.dng", rec(10, "ea", None));
        b.put(&r, "b.dng", rec(20, "eb", Some(5)));
        write(&mut a);
        write(&mut b);
        let mut c = ObjectIndex::default();
        c.open(&dir);
        assert_eq!(c.get(&r, "a.dng").map(|x| (x.size, x.etag)), Some((10, "ea".into())));
        assert_eq!(c.get(&r, "b.dng").map(|x| (x.size, x.modified)), Some((20, Some(5))));
        // one drops an entry: gone for the next to open, the other's kept
        b.remove(&r, "b.dng");
        write(&mut b);
        let mut c = ObjectIndex::default();
        c.open(&dir);
        assert!(c.get(&r, "b.dng").is_none() && c.get(&r, "a.dng").is_some());
        // the same id naming another bucket: nothing of the old one
        let other = BucketRef { bucket: "photos-2".into(), ..reference() };
        assert!(c.get(&other, "a.dng").is_none());

        // a file that doesn't read: empty, and the next write replaces it
        std::fs::write(dir.join(FILE), b"{ not json").unwrap();
        let mut d = ObjectIndex::default();
        d.open(&dir);
        assert!(d.get(&r, "a.dng").is_none());
        d.put(&r, "c.dng", rec(30, "ec", None));
        write(&mut d);
        let mut e = ObjectIndex::default();
        e.open(&dir);
        assert!(e.get(&r, "c.dng").is_some());

        // bounded: the oldest go
        let mut sections = BTreeMap::new();
        for (i, key) in ["old", "mid", "new"].iter().enumerate() {
            apply(&mut sections, "main", key, "d", &Change::Put(Rec { seen: i as u64, ..rec(1, "e", None) }));
        }
        cap(&mut sections, 2);
        let left: Vec<&String> = sections["main"].objects.keys().collect();
        assert_eq!(left, ["mid", "new"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

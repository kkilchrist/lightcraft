//! The object index kept on this computer: what is known of the objects in each bucket reference (size, ETag, when
//! it was modified), so a session that starts later reads a photo's ranges without asking for its size first.
//!
//! It is `objects.json` in the folder of the cache of originals, never in a library: per reference id and bucket
//! (provider, endpoint and bucket name: two libraries that use one reference id for different buckets each have
//! their own section, and neither reads or clears the other's), the entries by key. It is only ever a hint. A ranged read sends
//! `If-Match` with the ETag kept here, so an entry that is out of date fails that read, is dropped, and is asked for
//! afresh ([`super::BucketStore`]). A file that is missing or doesn't read is an empty index.
//!
//! Two processes may share the folder: a write reads the file again under `index.lock` (the cache index's lock) and
//! merges, the entry seen last winning, then replaces the file atomically. An entry that was dropped leaves the time
//! it was dropped (kept for [`REMOVED_KEPT`]), in the file and in memory: what another writer, or an older read of
//! the file, still holds of it from before that time never puts it back. At most [`MAX_ENTRIES`] entries are kept,
//! the ones seen longest ago dropped first. A file larger than [`MAX_FILE_BYTES`] isn't parsed: the index starts
//! empty, and says so in the log. Nothing is written unless something changed.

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

/// The largest index file that is read (about three times what [`MAX_ENTRIES`] entries take).
pub const MAX_FILE_BYTES: u64 = 256 << 20;

/// How long the time an entry was dropped is kept.
pub const REMOVED_KEPT: Duration = Duration::from_secs(7 * 24 * 3600);

/// 2: sections by reference id and bucket, with the entries dropped. (1: one section per reference id.)
const VERSION: u32 = 2;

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
    /// Entries dropped, and when (Unix seconds): one seen before that isn't put back.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    removed: BTreeMap<String, u64>,
}

/// The name of the section of reference `id` at the bucket `destination` ([`destination_of`]).
fn section_key(id: &str, destination: &str) -> String {
    format!("{id}\n{destination}")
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
    /// The file in `dir` was read ([`Self::loaded`]). Until then the index knows only what this session learned.
    loaded: bool,
}

/// The index file in `dir` (missing, too large, or not an index: empty). Reads and parses the file: never on the
/// window's thread ([`ObjectIndex::open`] reads nothing).
pub fn read_file(dir: &Path) -> Disk {
    Disk(read(dir, MAX_FILE_BYTES))
}

/// What [`read_file`] read.
pub struct Disk(BTreeMap<String, Section>);

fn read(dir: &Path, max_bytes: u64) -> BTreeMap<String, Section> {
    let path = dir.join(FILE);
    // (sized before it is read: a file that grew out of bounds, or isn't ours, is never held in memory or parsed)
    match std::fs::metadata(&path) {
        Ok(m) if m.len() > max_bytes => {
            log::warn!("bucket cache {}: {FILE} is {} bytes (over {max_bytes}): started empty", dir.display(), m.len());
            return BTreeMap::new();
        }
        Ok(_) => {}
        Err(_) => return BTreeMap::new(),
    }
    let Ok(bytes) = std::fs::read(&path) else { return BTreeMap::new() };
    if bytes.len() as u64 > max_bytes {
        log::warn!("bucket cache {}: {FILE} is over {max_bytes} bytes: started empty", dir.display());
        return BTreeMap::new();
    }
    match serde_json::from_slice::<IndexFile>(&bytes) {
        Ok(f) if f.version == VERSION => f.references,
        // (version 1: a section per reference id, of the one bucket it names)
        Ok(f) if f.version == 1 => f.references.into_iter().map(|(id, s)| (section_key(&id, &s.destination), s)).collect(),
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
    let section =
        sections.entry(section_key(reference, destination)).or_insert_with(|| Section { destination: destination.to_string(), ..Section::default() });
    apply_in(section, key, change);
}

fn apply_in(section: &mut Section, key: &str, change: &Change) {
    match change {
        Change::Put(rec) => {
            // (dropped after this was seen: it is what was dropped. Seen in the same second: said again after)
            if section.removed.get(key).is_some_and(|at| *at > rec.seen) {
                return;
            }
            if section.objects.get(key).is_none_or(|have| have.seen <= rec.seen) {
                section.objects.insert(key.to_string(), rec.clone());
                section.removed.remove(key);
            }
        }
        Change::Removed(at) => {
            if section.objects.get(key).is_some_and(|have| have.seen <= *at) {
                section.objects.remove(key);
            }
            if !section.objects.contains_key(key) {
                let kept = section.removed.entry(key.to_string()).or_insert(*at);
                *kept = (*kept).max(*at);
            }
        }
    }
}

/// Take what the file holds into `sections` (memory): an entry seen later wins, and one dropped here since it was
/// seen stays dropped, so an older read of the file never puts back what was removed meanwhile.
fn merge(sections: &mut BTreeMap<String, Section>, disk: BTreeMap<String, Section>) {
    for (name, theirs) in disk {
        let section = sections.entry(name).or_insert_with(|| Section { destination: theirs.destination.clone(), ..Section::default() });
        for (key, at) in &theirs.removed {
            apply_in(section, key, &Change::Removed(*at));
        }
        for (key, rec) in theirs.objects {
            apply_in(section, &key, &Change::Put(rec));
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
    sections.retain(|_, s| !s.objects.is_empty() || !s.removed.is_empty());
}

/// Forget when entries were dropped once that is longer ago than [`REMOVED_KEPT`].
fn expire_removed(sections: &mut BTreeMap<String, Section>, now: u64) {
    let oldest = now.saturating_sub(REMOVED_KEPT.as_secs());
    for s in sections.values_mut() {
        s.removed.retain(|_, at| *at >= oldest);
    }
    sections.retain(|_, s| !s.objects.is_empty() || !s.removed.is_empty());
}

impl ObjectIndex {
    /// Use the index in cache folder `dir`. Nothing is read here (this runs where a library opens, which in a window
    /// is its thread): the file is read by whoever calls [`read_file`] off that thread and hands it to
    /// [`Self::loaded`]. Until then the index holds what this session learns.
    pub fn open(&mut self, dir: &Path) {
        if self.dir.as_deref() == Some(dir) {
            return;
        }
        self.dir = Some(dir.to_path_buf());
        self.sections = BTreeMap::new();
        self.changed.clear();
        self.written = None;
        self.loaded = false;
    }

    /// The folder whose index file hasn't been read yet, if any.
    pub fn to_load(&self) -> Option<PathBuf> {
        self.dir.clone().filter(|_| !self.loaded)
    }

    /// The index file of `dir` was read: taken in under what this session learned meanwhile.
    pub fn loaded(&mut self, dir: &Path, disk: Disk) {
        if self.dir.as_deref() != Some(dir) || self.loaded {
            return;
        }
        merge(&mut self.sections, disk.0);
        self.loaded = true;
    }

    /// What is kept of `key` in reference `r`: of the bucket `r` names, never of another one under the same id.
    pub fn get(&self, r: &BucketRef, key: &str) -> Option<Rec> {
        self.sections.get(&section_key(&r.id, &destination_of(r)))?.objects.get(key).cloned()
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
                // Merged into what is in memory, never put in its place: the file as this write read it can be older
                // than what another write of this process has since taken in, and an entry dropped in memory
                // meanwhile stays dropped (its time is kept).
                merge(&mut self.sections, merged);
                // (what was learned while the file was being written)
                for ((reference, key), (destination, change)) in &self.changed {
                    apply(&mut self.sections, reference, key, destination, change);
                }
                self.loaded = true;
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
        let mut sections = read(&dir, MAX_FILE_BYTES);
        for ((reference, key), (destination, change)) in &changes {
            apply(&mut sections, reference, key, destination, change);
        }
        expire_removed(&mut sections, now_s());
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

    /// An index of `dir` with its file read, as the store has it once its loader ran.
    fn opened(dir: &Path) -> ObjectIndex {
        let mut index = ObjectIndex::default();
        index.open(dir);
        index.loaded(dir, read_file(dir));
        index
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
        let (mut a, mut b) = (opened(&dir), opened(&dir));
        a.put(&r, "a.dng", rec(10, "ea", None));
        b.put(&r, "b.dng", rec(20, "eb", Some(5)));
        write(&mut a);
        write(&mut b);
        let c = opened(&dir);
        assert_eq!(c.get(&r, "a.dng").map(|x| (x.size, x.etag)), Some((10, "ea".into())));
        assert_eq!(c.get(&r, "b.dng").map(|x| (x.size, x.modified)), Some((20, Some(5))));
        // one drops an entry: gone for the next to open, the other's kept
        b.remove(&r, "b.dng");
        write(&mut b);
        let c = opened(&dir);
        assert!(c.get(&r, "b.dng").is_none() && c.get(&r, "a.dng").is_some());
        // the same id naming another bucket: nothing of the old one
        let other = BucketRef { bucket: "photos-2".into(), ..reference() };
        assert!(c.get(&other, "a.dng").is_none());

        // a file that doesn't read: empty, and the next write replaces it
        std::fs::write(dir.join(FILE), b"{ not json").unwrap();
        let mut d = opened(&dir);
        assert!(d.get(&r, "a.dng").is_none());
        d.put(&r, "c.dng", rec(30, "ec", None));
        write(&mut d);
        let e = opened(&dir);
        assert!(e.get(&r, "c.dng").is_some());

        // bounded: the oldest go
        let mut sections = BTreeMap::new();
        for (i, key) in ["old", "mid", "new"].iter().enumerate() {
            apply(&mut sections, "main", key, "d", &Change::Put(Rec { seen: i as u64, ..rec(1, "e", None) }));
        }
        cap(&mut sections, 2);
        let left: Vec<&String> = sections[&section_key("main", "d")].objects.keys().collect();
        assert_eq!(left, ["mid", "new"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An entry that was dropped is not put back by an older picture of the index: not by a write of this process
    /// that read the file before the drop and is taken in after it, and not by another process that still holds the
    /// entry as it saw it before. What the bucket says after the drop is kept.
    #[test]
    fn a_dropped_entry_is_not_put_back_by_an_older_read() {
        let dir = crate::tests_xmp::temp_dir("bucket-objects-race");
        std::fs::create_dir_all(&dir).unwrap();
        let r = reference();
        let mut a = opened(&dir);
        apply(&mut a.sections, "main", "k.dng", &destination_of(&r), &Change::Put(Rec { seen: 100, ..rec(10, "old", None) }));
        a.changed.insert(("main".into(), "k.dng".into()), (destination_of(&r), Change::Put(Rec { seen: 100, ..rec(10, "old", None) })));
        write(&mut a);
        // another process holds the entry as it was
        let mut b = opened(&dir);
        assert!(b.get(&r, "k.dng").is_some());

        // two writes of this process overlap: the first is taken (it reads the file, with the entry), the entry is
        // dropped, the second write (the drop) runs and ends, and only then the first one ends
        a.put(&r, "other.dng", rec(1, "eo", None));
        let first = a.begin_write().unwrap();
        a.remove(&r, "k.dng");
        let second = a.begin_write().unwrap();
        let first = first.run();
        let second = second.run();
        a.end_write(second);
        a.end_write(first);
        assert!(a.get(&r, "k.dng").is_none(), "the older read doesn't put it back in memory");
        assert!(a.get(&r, "other.dng").is_some());
        assert!(opened(&dir).get(&r, "k.dng").is_none(), "nor in the file");

        // the other process writes what it still holds (seen before the drop): it stays dropped, there and here
        b.changed.insert(("main".into(), "k.dng".into()), (destination_of(&r), Change::Put(Rec { seen: 100, ..rec(10, "old", None) })));
        write(&mut b);
        assert!(b.get(&r, "k.dng").is_none(), "the drop reaches the other process");
        assert!(opened(&dir).get(&r, "k.dng").is_none());
        // what the bucket says now is kept
        b.put(&r, "k.dng", rec(11, "new", None));
        write(&mut b);
        assert_eq!(opened(&dir).get(&r, "k.dng").map(|x| x.etag), Some("new".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two libraries on one computer use the same reference id for different buckets: each has its own entries, and
    /// neither clears nor reads the other's. An index file from before sections were per bucket still reads.
    #[test]
    fn one_reference_id_for_two_buckets_keeps_two_sections() {
        let dir = crate::tests_xmp::temp_dir("bucket-objects-two");
        std::fs::create_dir_all(&dir).unwrap();
        let (one, two) = (reference(), BucketRef { bucket: "photos-2".into(), ..reference() });
        let mut a = opened(&dir);
        a.put(&one, "a.dng", rec(10, "e1", None));
        write(&mut a);
        // (the other library, opened later with the same cache folder)
        let mut b = opened(&dir);
        b.put(&two, "a.dng", rec(20, "e2", None));
        b.put(&two, "b.dng", rec(21, "e3", None));
        write(&mut b);
        a.put(&one, "c.dng", rec(12, "e4", None));
        write(&mut a);
        let c = opened(&dir);
        assert_eq!(c.get(&one, "a.dng").map(|x| x.size), Some(10), "the first library's entry outlives the second's writes");
        assert_eq!(c.get(&two, "a.dng").map(|x| x.size), Some(20));
        assert!(c.get(&one, "b.dng").is_none() && c.get(&two, "c.dng").is_none(), "neither reads the other's");

        let v1 = serde_json::json!({"version": 1, "references": {"main": {"destination": destination_of(&one),
            "objects": {"old.dng": {"size": 5, "etag": "e", "seen": 1}}}}});
        std::fs::write(dir.join(FILE), serde_json::to_vec(&v1).unwrap()).unwrap();
        let d = opened(&dir);
        assert_eq!(d.get(&one, "old.dng").map(|x| x.size), Some(5));
        assert!(d.get(&two, "old.dng").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The index file is only parsed up to a size; a larger one is an empty index (said in the log) that the next
    /// write replaces. Opening the index reads nothing: its file is read by a loader, off the window's thread. And a
    /// write happens only when something changed: saying again what is known is not a change.
    #[test]
    fn the_index_file_is_bounded_read_by_its_loader_and_written_only_when_changed() {
        let dir = crate::tests_xmp::temp_dir("bucket-objects-bounds");
        std::fs::create_dir_all(&dir).unwrap();
        let r = reference();
        let mut a = opened(&dir);
        a.put(&r, "a.dng", rec(10, "ea", None));
        write(&mut a);
        let size = std::fs::metadata(dir.join(FILE)).unwrap().len();
        assert!(!read(&dir, size).is_empty() && read(&dir, size - 1).is_empty(), "over the bound: not parsed");

        let mut lazy = ObjectIndex::default();
        lazy.open(&dir);
        assert!(lazy.get(&r, "a.dng").is_none() && lazy.to_load().is_some(), "opening reads nothing");
        lazy.put(&r, "b.dng", rec(20, "eb", None));
        lazy.loaded(&dir, read_file(&dir));
        assert!(lazy.get(&r, "a.dng").is_some() && lazy.get(&r, "b.dng").is_some() && lazy.to_load().is_none());

        // said again, unchanged: nothing to write
        let mut again = opened(&dir);
        let known = again.get(&r, "a.dng").unwrap();
        again.put(&r, "a.dng", known);
        assert!(!again.due() && again.begin_write().is_none());
        again.put(&r, "a.dng", rec(11, "ea2", None));
        assert!(again.due() && again.begin_write().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

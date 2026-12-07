//! Request accounting: counts, bytes and wall time per operation and per caller label.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::thread::ThreadId;
use std::time::Duration;

/// The kind of request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OpKind {
    List,
    Head,
    /// A ranged read into memory.
    GetRange,
    /// A whole object streamed to a file.
    GetFile,
    Put,
}

impl OpKind {
    pub fn name(self) -> &'static str {
        match self {
            OpKind::List => "list",
            OpKind::Head => "head",
            OpKind::GetRange => "get-range",
            OpKind::GetFile => "get-file",
            OpKind::Put => "put",
        }
    }
}

/// Totals for one operation kind under one label (or for everything, in [`Snapshot::total`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub op: Option<OpKind>,
    pub label: Option<String>,
    /// HTTP requests sent, retries included.
    pub requests: u64,
    /// Of those, the ones that were retries.
    pub retries: u64,
    /// Operations that ended in an error (after retries).
    pub errors: u64,
    /// Response body bytes received.
    pub bytes_down: u64,
    /// Request body bytes sent.
    pub bytes_up: u64,
    /// Wall time spent in requests.
    pub wall: Duration,
}

impl Record {
    fn add(&mut self, o: &Record) {
        self.requests += o.requests;
        self.retries += o.retries;
        self.errors += o.errors;
        self.bytes_down += o.bytes_down;
        self.bytes_up += o.bytes_up;
        self.wall += o.wall;
    }
}

/// A copy of the counters at one moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub total: Record,
    /// One record per (operation, label), sorted.
    pub by_op: Vec<Record>,
}

#[derive(Default)]
struct State {
    records: HashMap<(OpKind, Option<String>), Record>,
    labels: HashMap<ThreadId, String>,
}

/// Thread-safe request totals. Shared by a [`crate::Client`] (see `Client::counters`) and safe to
/// share between clients. A label set with [`Counters::scope`] applies to requests made on the
/// calling thread until the guard drops.
#[derive(Default)]
pub struct Counters {
    state: Mutex<State>,
}

/// Restores the thread's previous label when dropped.
pub struct LabelGuard<'a> {
    counters: &'a Counters,
    previous: Option<String>,
}

impl Drop for LabelGuard<'_> {
    fn drop(&mut self) {
        let id = std::thread::current().id();
        let mut s = self.counters.lock();
        match self.previous.take() {
            Some(p) => s.labels.insert(id, p),
            None => s.labels.remove(&id),
        };
    }
}

impl Counters {
    pub fn new() -> Counters {
        Counters::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // a panic elsewhere while holding the lock leaves plain numbers: still usable
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Attribute this thread's requests to `label` (such as `thumbnail:<key>`) until the guard drops.
    pub fn scope(&self, label: impl Into<String>) -> LabelGuard<'_> {
        let previous = self.lock().labels.insert(std::thread::current().id(), label.into());
        LabelGuard { counters: self, previous }
    }

    pub(crate) fn record(&self, op: OpKind, r: Record) {
        let mut s = self.lock();
        let label = s.labels.get(&std::thread::current().id()).cloned();
        let e = s.records.entry((op, label.clone())).or_insert_with(|| Record { op: Some(op), label, ..Record::default() });
        e.add(&r);
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = self.lock();
        let mut by_op: Vec<Record> = s.records.values().cloned().collect();
        by_op.sort_by(|a, b| (a.op, &a.label).cmp(&(b.op, &b.label)));
        let mut total = Record::default();
        by_op.iter().for_each(|r| total.add(r));
        Snapshot { total, by_op }
    }

    /// The counts so far, and start again from zero (labels stay).
    pub fn take(&self) -> Snapshot {
        let snap = self.snapshot();
        self.lock().records.clear();
        snap
    }

    pub fn reset(&self) {
        self.lock().records.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(down: u64) -> Record {
        Record { requests: 1, bytes_down: down, ..Record::default() }
    }

    #[test]
    fn labels_are_per_thread_and_nest() {
        let c = Counters::new();
        c.record(OpKind::Head, one(0));
        {
            let _a = c.scope("thumbnail:a");
            c.record(OpKind::GetRange, one(10));
            {
                let _b = c.scope("preview:b");
                c.record(OpKind::GetRange, one(5));
            }
            // another thread's requests are not under this thread's label
            std::thread::scope(|s| {
                s.spawn(|| c.record(OpKind::GetRange, one(1)));
            });
            c.record(OpKind::GetRange, one(10));
        }
        c.record(OpKind::GetRange, one(1));
        let snap = c.snapshot();
        let get = |label: Option<&str>| snap.by_op.iter().find(|r| r.op == Some(OpKind::GetRange) && r.label.as_deref() == label).cloned();
        assert_eq!(get(Some("thumbnail:a")).map(|r| (r.requests, r.bytes_down)), Some((2, 20)));
        assert_eq!(get(Some("preview:b")).map(|r| r.requests), Some(1));
        assert_eq!(get(None).map(|r| r.requests), Some(2));
        assert_eq!(snap.total.requests, 6);
        assert_eq!(c.take(), snap);
        assert_eq!(c.snapshot().total.requests, 0);
    }
}

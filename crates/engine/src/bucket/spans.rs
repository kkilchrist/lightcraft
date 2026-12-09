//! The bytes held of an object that is read in ranges ([`super::store`]): what was fetched, by where it starts, and
//! the arithmetic that says what a read still has to ask for.

use std::collections::BTreeMap;

/// The bytes held of one object: spans that neither overlap nor touch, by their first byte's offset.
#[derive(Default)]
pub(super) struct Spans {
    spans: BTreeMap<u64, Vec<u8>>,
}

impl Spans {
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// The bytes held.
    pub fn bytes(&self) -> u64 {
        self.spans.values().map(|s| s.len() as u64).sum()
    }

    /// Hold `data`, the object's bytes from `start`: joined with the spans it overlaps or touches, so a range that is
    /// all held is always inside one span. Where both have a byte, `data`'s is kept (they are of one version).
    pub fn insert(&mut self, start: u64, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        let end = start + data.len() as u64;
        let near: Vec<u64> = self.spans.range(..=end).rev().take_while(|(s, d)| **s + d.len() as u64 >= start).map(|(s, _)| *s).collect();
        if near.is_empty() {
            self.spans.insert(start, data);
            return;
        }
        let olds: Vec<(u64, Vec<u8>)> = near.into_iter().filter_map(|s| self.spans.remove_entry(&s)).collect();
        let first = olds.iter().map(|(s, _)| *s).min().map_or(start, |s| s.min(start));
        let last = olds.iter().map(|(s, d)| *s + d.len() as u64).max().map_or(end, |e| e.max(end));
        let mut joined = vec![0u8; (last - first) as usize];
        for (s, d) in olds.iter().chain(std::iter::once(&(start, data))) {
            let at = (*s - first) as usize;
            if let Some(to) = joined.get_mut(at..at + d.len()) {
                to.copy_from_slice(d);
            }
        }
        self.spans.insert(first, joined);
    }

    /// The span that holds the byte at `at`: where it starts, and its bytes.
    fn holding(&self, at: u64) -> Option<(u64, &[u8])> {
        let (s, d) = self.spans.range(..=at).next_back()?;
        (*s + d.len() as u64 > at).then_some((*s, d.as_slice()))
    }

    /// Fill `buf` with the bytes from `offset`; `false` (and `buf` untouched) when they are not all held.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> bool {
        let Some((s, d)) = self.holding(offset) else { return buf.is_empty() };
        let at = (offset - s) as usize;
        match d.get(at..at + buf.len()) {
            Some(from) => {
                buf.copy_from_slice(from);
                true
            }
            None => false,
        }
    }

    /// The parts of `start..end` that are not held, in order.
    pub fn missing(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut at = self.holding(start).map_or(start, |(s, d)| s + d.len() as u64);
        if at >= end {
            return out;
        }
        for (s, d) in self.spans.range(at..end) {
            if *s > at {
                out.push((at, *s));
            }
            at = *s + d.len() as u64;
        }
        if at < end {
            out.push((at, end));
        }
        out
    }

    /// Where the first span at or after `at` starts.
    pub fn next_start(&self, at: u64) -> Option<u64> {
        self.spans.range(at..).next().map(|(s, _)| *s)
    }

    /// Take in `other`'s spans, each only when it fits in what is left of `room` bytes (which it then uses up).
    pub fn absorb(&mut self, other: Spans, room: &mut u64) {
        for (start, data) in other.spans {
            let n = data.len() as u64;
            if n <= *room {
                *room -= n;
                self.insert(start, data);
            }
        }
    }
}

/// The ranges `start..end` in `ranges` as one sorted list of ranges that neither overlap nor touch, each cut to
/// `..len` (an empty or backwards range is dropped).
pub(super) fn union(ranges: &[(u64, u64)], len: u64) -> Vec<(u64, u64)> {
    let mut sorted: Vec<(u64, u64)> = ranges.iter().map(|&(s, e)| (s, e.min(len))).filter(|(s, e)| s < e).collect();
    sorted.sort_unstable();
    joined(sorted, 0)
}

/// `pieces` (sorted by start) with those at most `gap` bytes apart made one.
pub(super) fn joined(pieces: Vec<(u64, u64)>, gap: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(pieces.len());
    for (s, e) in pieces {
        match out.last_mut() {
            Some(last) if s <= last.1.saturating_add(gap) => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 % 251) as u8).collect()
    }

    fn held(o: &[u8], ranges: &[(usize, usize)]) -> Spans {
        let mut s = Spans::default();
        for &(a, b) in ranges {
            s.insert(a as u64, o[a..b].to_vec());
        }
        s
    }

    /// Whatever order and overlap the pieces arrive in, a range reads back as the object's bytes exactly when every
    /// byte of it was given, and what is missing is the rest.
    #[test]
    fn spans_read_back_what_they_were_given() {
        let o = object(1000);
        let s = held(&o, &[(300, 400), (100, 200), (390, 500), (200, 250), (700, 701)]);
        assert_eq!(s.bytes(), 351, "overlapping bytes are held once");
        let mut buf = vec![0u8; 150];
        assert!(s.read(100, &mut buf), "two pieces that touch read as one");
        assert_eq!(buf, o[100..250]);
        let mut buf = vec![0u8; 200];
        assert!(s.read(300, &mut buf));
        assert_eq!(buf, o[300..500]);
        assert!(!s.read(240, &mut [0u8; 20]), "a hole in the middle");
        assert!(!s.read(0, &mut [0u8; 1]));
        assert!(!s.read(699, &mut [0u8; 2]));
        assert_eq!(s.missing(0, 1000), vec![(0, 100), (250, 300), (500, 700), (701, 1000)]);
        assert_eq!(s.missing(120, 480), vec![(250, 300)]);
        assert_eq!(s.missing(310, 320), vec![]);
        assert_eq!(s.next_start(250), Some(300));
        assert_eq!(s.next_start(701), None);
    }

    #[test]
    fn ranges_are_united_and_near_ones_joined() {
        assert_eq!(union(&[(50, 60), (10, 20), (15, 30), (30, 40), (90, 200), (7, 7)], 100), vec![(10, 40), (50, 60), (90, 100)]);
        assert_eq!(joined(vec![(0, 10), (15, 20), (26, 30), (100, 110)], 5), vec![(0, 20), (26, 30), (100, 110)]);
    }

    /// Spans handed on are taken while there is room, whole or not at all.
    #[test]
    fn absorbing_keeps_to_the_room() {
        let o = object(1000);
        let mut kept = held(&o, &[(0, 100)]);
        let mut room = 150;
        kept.absorb(held(&o, &[(100, 200), (400, 600), (900, 950)]), &mut room);
        assert_eq!((kept.bytes(), room), (250, 0));
        assert_eq!(kept.missing(0, 1000), vec![(200, 900), (950, 1000)]);
    }
}

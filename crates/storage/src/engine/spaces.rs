//! The two versioned keyspaces, `data` and `separate`, and routing between
//! them (ADR-0045 §2).
//!
//! A separately backed-up table gets an ID at or above
//! [`SEPARATE_TABLE_BASE`], and every key begins with its table's ID, so
//! the key alone says where it lives: rows and index entries of separate
//! tables in `separate`, everything else, the catalog included, in `data`.
//! Writes, replicated log entries and snapshot installs route the same way
//! on every replica, with no catalog lookup. A range read merges the two
//! keyspaces into one stream in key order.

use std::ops::Bound;

use fjall::{Guard, Iter, Keyspace};

use crate::encoding::tags::INT4;

/// The lowest table ID of a separately backed-up table: bit 30 set.
pub(crate) const SEPARATE_TABLE_BASE: i32 = 1 << 30;

/// The first two bytes of every separate key: the `int4` tag, then the
/// sign-flipped high byte of an ID with bit 30 set.
const SEPARATE_START: [u8; 2] = [INT4, 0xC0];

/// The first key after every separate key: the tag after `int4`.
const SEPARATE_END: [u8; 1] = [INT4 + 1];

/// Return whether `key` (unversioned or versioned) belongs to a separate
/// table.
pub(crate) fn is_separate(key: &[u8]) -> bool {
    key.len() >= 2 && key[0] == INT4 && key[1] >= SEPARATE_START[1]
}

/// Which keyspaces an export covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sections {
    /// Both: a replica snapshot.
    All,
    /// `data` only: a main backup (ADR-0045 §4).
    Main,
    /// `separate` only: a separate backup.
    Separate,
}

impl Sections {
    /// Return whether the export includes `data`.
    pub(crate) fn data(self) -> bool {
        matches!(self, Self::All | Self::Main)
    }

    /// Return whether the export includes `separate`.
    pub(crate) fn separate(self) -> bool {
        matches!(self, Self::All | Self::Separate)
    }
}

/// One generation's versioned keyspaces.
#[derive(Clone)]
pub(crate) struct Spaces {
    /// Rows, index entries and the catalog.
    pub(crate) data: Keyspace,
    /// Separately backed-up tables' rows and index entries.
    pub(crate) separate: Keyspace,
}

impl Spaces {
    /// Return the keyspace holding `key`.
    pub(crate) fn for_key(&self, key: &[u8]) -> &Keyspace {
        if is_separate(key) { &self.separate } else { &self.data }
    }

    /// Return the versions in `bounds` across both keyspaces, merged in key
    /// order either way, skipping a keyspace the bounds can't reach.
    pub(crate) fn range(&self, bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Chained {
        self.range_in(bounds, Sections::All, |ks, b| ks.range(b))
    }

    /// Return the versions in `bounds` in the keyspaces `sections` names,
    /// read with `read` (a keyspace's own range, or a snapshot's).
    ///
    /// Separate keys fill one stretch of the key order, from
    /// [`SEPARATE_START`] up to [`SEPARATE_END`]; `data` is skipped when the
    /// bounds lie inside it and `separate` when they miss it.
    pub(crate) fn range_in(
        &self,
        bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>),
        sections: Sections,
        read: impl Fn(&Keyspace, (Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Iter,
    ) -> Chained {
        let lower = match &bounds.0 {
            Bound::Included(k) | Bound::Excluded(k) => Some(k.as_slice()),
            Bound::Unbounded => None,
        };
        let upper = match &bounds.1 {
            Bound::Included(k) | Bound::Excluded(k) => Some(k.as_slice()),
            Bound::Unbounded => None,
        };
        let inside = lower.is_some_and(|l| l >= SEPARATE_START.as_slice())
            && upper.is_some_and(|u| u < SEPARATE_END.as_slice());
        let misses = upper.is_some_and(|u| u < SEPARATE_START.as_slice())
            || lower.is_some_and(|l| l >= SEPARATE_END.as_slice());
        let data = (sections.data() && !inside).then(|| read(&self.data, bounds.clone()));
        let separate = (sections.separate() && !misses).then(|| read(&self.separate, bounds));
        Chained {
            data: Side::new(data),
            separate: Side::new(separate),
        }
    }
}

/// A key-value pair read from a keyspace.
pub(crate) type Pair = fjall::Result<fjall::KvPair>;

/// One keyspace's half of a [`Chained`] merge: its iterator, and the pair
/// each end has read ahead to compare.
struct Side {
    /// The keyspace's iterator, `None` if skipped.
    iter: Option<Iter>,
    /// The pair read from the front and not yet yielded.
    front: Option<Pair>,
    /// The pair read from the back and not yet yielded.
    back: Option<Pair>,
}

impl Side {
    /// Start reading `iter`.
    fn new(iter: Option<Iter>) -> Self {
        Self { iter, front: None, back: None }
    }

    /// Return the next pair from the front without taking it. Once the
    /// iterator is used up, the back's read-ahead pair is the last one left.
    fn peek_front(&mut self) -> Option<&Pair> {
        if self.front.is_none() {
            self.front = self
                .iter
                .as_mut()
                .and_then(Iterator::next)
                .map(Guard::into_inner)
                .or_else(|| self.back.take());
        }
        self.front.as_ref()
    }

    /// Return the next pair from the back without taking it.
    fn peek_back(&mut self) -> Option<&Pair> {
        if self.back.is_none() {
            self.back = self
                .iter
                .as_mut()
                .and_then(DoubleEndedIterator::next_back)
                .map(Guard::into_inner)
                .or_else(|| self.front.take());
        }
        self.back.as_ref()
    }
}

/// Return the key of a read pair; an error sorts first, so it surfaces.
fn key_of(pair: &Pair) -> Option<&[u8]> {
    pair.as_ref().ok().map(|(k, _)| &k[..])
}

/// Versions from `data` and `separate`, merged in key order. Every key is in
/// one keyspace only, so no two pairs tie.
pub(crate) struct Chained {
    data: Side,
    separate: Side,
}

impl Iterator for Chained {
    type Item = Pair;

    /// Yield whichever keyspace's next pair has the lower key.
    fn next(&mut self) -> Option<Pair> {
        let data = self.data.peek_front().map(key_of);
        let separate = self.separate.peek_front().map(key_of);
        let from_data = match (data, separate) {
            (None, None) => return None,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(d), Some(s)) => d <= s,
        };
        if from_data { self.data.front.take() } else { self.separate.front.take() }
    }
}

impl DoubleEndedIterator for Chained {
    /// Yield whichever keyspace's last pair has the higher key.
    fn next_back(&mut self) -> Option<Pair> {
        let data = self.data.peek_back().map(key_of);
        let separate = self.separate.peek_back().map(key_of);
        let from_data = match (data, separate) {
            (None, None) => return None,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            // An error (`None` key) sorts last here, so it surfaces too.
            (Some(d), Some(s)) => d.is_none() || (s.is_some() && d > s),
        };
        if from_data { self.data.back.take() } else { self.separate.back.take() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{Datum, KeyBuilder, SortOrder};

    /// Return the key prefix of table `id`.
    fn table(id: i32) -> Vec<u8> {
        let mut builder = KeyBuilder::new();
        builder.push(&Datum::Int4(id), SortOrder::ASC);
        builder.finish().unwrap()
    }

    /// Only tables at or above the base are separate, and they sort after
    /// every other table.
    #[test]
    fn separate_ids_route_and_sort_last() {
        for id in [1, 4, 100, SEPARATE_TABLE_BASE - 1, -5] {
            assert!(!is_separate(&table(id)), "{id}");
        }
        for id in [SEPARATE_TABLE_BASE, SEPARATE_TABLE_BASE + 100, i32::MAX] {
            assert!(is_separate(&table(id)), "{id}");
            assert!(table(id) > table(SEPARATE_TABLE_BASE - 1));
        }
        assert!(!is_separate(b""));
        assert!(!is_separate(&[INT4]));
    }

    /// Writes land in their table's keyspace; reads, exports and GC see
    /// both; a snapshot installed elsewhere puts each key back where it
    /// belongs.
    #[test]
    fn keys_live_in_their_tables_keyspace() {
        use crate::Timestamp;
        use crate::engine::Engine;
        use crate::encoding::split_versioned_key;

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let (main, separate) = (table(200), table(SEPARATE_TABLE_BASE + 7));
        let write = |ts: u64, key: &[u8], value: Option<&[u8]>| {
            let ts = Timestamp::from_raw(ts);
            engine.commit_group(ts, [(ts, key, value)], &[], crate::Durability::Buffered).unwrap();
        };
        write(1, &main, Some(b"m1"));
        write(2, &separate, Some(b"s1"));
        write(3, &separate, Some(b"s2"));
        let keys = |ks: &Keyspace| -> Vec<Vec<u8>> {
            ks.iter().map(|g| split_versioned_key(&g.key().unwrap()).unwrap().0.to_vec()).collect()
        };
        let spaces = engine.spaces();
        assert_eq!(keys(&spaces.data), std::slice::from_ref(&main), "data holds the main key only");
        assert_eq!(keys(&spaces.separate), [separate.clone(), separate.clone()], "separate holds both versions");
        let read = crate::engine::mvcc::read_many(&spaces, &[main.clone().into(), separate.clone().into()], Timestamp::from_raw(10)).unwrap();
        assert_eq!(read, [Some(bytes::Bytes::from_static(b"m1")), Some(bytes::Bytes::from_static(b"s2"))]);
        let both: Vec<Vec<u8>> = spaces.range((Bound::Unbounded, Bound::Unbounded)).map(|p| split_versioned_key(&p.unwrap().0).unwrap().0.to_vec()).collect();
        assert_eq!(both, [main.clone(), separate.clone(), separate.clone()], "one ordered stream");
        let back: Vec<Vec<u8>> = spaces.range((Bound::Unbounded, Bound::Unbounded)).rev().map(|p| split_versioned_key(&p.unwrap().0).unwrap().0.to_vec()).collect();
        assert_eq!(back, [separate.clone(), separate.clone(), main.clone()], "and in reverse");

        // GC removes the separate table's shadowed version too.
        let chunk = crate::engine::gc::collect_chunk(&engine, None, Timestamp::from_raw(3), 100).unwrap();
        assert_eq!(chunk.removed, 1);
        assert_eq!(keys(&engine.spaces().separate), std::slice::from_ref(&separate));

        // A replica snapshot carries both; one keyspace alone is a backup's.
        let (view, spaces) = engine.view();
        let all = engine.export(&view, &spaces, &[]).unwrap();
        let export = |sections| {
            let (chunk, rest) = engine.export_chunk(&view, &spaces, sections, &[], super::super::snapshot::ExportCursor::default(), usize::MAX).unwrap();
            assert!(rest.is_none());
            chunk
        };
        let other_dir = tempfile::tempdir().unwrap();
        let other = Engine::open(other_dir.path()).unwrap();
        other.import(&all).unwrap();
        assert_eq!(keys(&other.spaces().data), std::slice::from_ref(&main));
        assert_eq!(keys(&other.spaces().separate), std::slice::from_ref(&separate));
        let (main_dir, separate_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let only_main = Engine::open(main_dir.path()).unwrap();
        only_main.import(&export(Sections::Main)).unwrap();
        assert_eq!((keys(&only_main.spaces().data).len(), keys(&only_main.spaces().separate).len()), (1, 0));
        let only_separate = Engine::open(separate_dir.path()).unwrap();
        only_separate.import(&export(Sections::Separate)).unwrap();
        assert_eq!((keys(&only_separate.spaces().data).len(), keys(&only_separate.spaces().separate).len()), (0, 1));
    }

    /// Reads merge the keyspaces in key order even when `data` holds keys
    /// on both sides of the separate stretch, from either end or both, and
    /// bounds inside the stretch or beyond it still find what they cover.
    #[test]
    fn ranges_merge_in_key_order() {
        use crate::Timestamp;
        use crate::engine::Engine;
        use crate::encoding::split_versioned_key;

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let below = table(5);
        let (s1, s2) = (table(SEPARATE_TABLE_BASE + 1), table(SEPARATE_TABLE_BASE + 2));
        let above = b"zz".to_vec();
        for (ts, key) in [(1, &above), (2, &s2), (3, &below), (4, &s1)] {
            let ts = Timestamp::from_raw(ts);
            engine.commit_group(ts, [(ts, key.as_slice(), Some(&b"v"[..]))], &[], crate::Durability::Buffered).unwrap();
        }
        let spaces = engine.spaces();
        assert_eq!(spaces.separate.iter().count(), 2);
        let key = |p: Pair| split_versioned_key(&p.unwrap().0).unwrap().0.to_vec();
        let ordered = vec![below.clone(), s1.clone(), s2.clone(), above.clone()];
        let all = || spaces.range((Bound::Unbounded, Bound::Unbounded));
        assert_eq!(all().map(key).collect::<Vec<_>>(), ordered);
        assert_eq!(all().rev().map(key).collect::<Vec<_>>(), ordered.iter().rev().cloned().collect::<Vec<_>>());
        // Taking from both ends meets in the middle without repeats.
        let mut both = all();
        let (a, z) = (key(both.next().unwrap()), key(both.next_back().unwrap()));
        let (b, y) = (key(both.next().unwrap()), key(both.next_back().unwrap()));
        assert_eq!([a, b, y, z], [below.clone(), s1.clone(), s2.clone(), above.clone()]);
        assert!(both.next().is_none() && both.next_back().is_none());

        let keys_in = |lower: &[u8], upper: &[u8]| -> Vec<Vec<u8>> {
            spaces.range((Bound::Included(lower.to_vec()), Bound::Excluded(upper.to_vec()))).map(key).collect()
        };
        assert_eq!(keys_in(&s1, &s2), std::slice::from_ref(&s1), "inside the stretch");
        assert_eq!(keys_in(&above, b"{"), std::slice::from_ref(&above), "beyond it");
        assert_eq!(keys_in(&below, &s1), std::slice::from_ref(&below), "before it");
    }

    /// An install that stops partway leaves both keyspaces of the current
    /// generation as they were, and the next open removes both staged ones.
    #[test]
    fn interrupted_installs_keep_both_keyspaces() {
        use crate::Timestamp;
        use crate::engine::Engine;

        let source_dir = tempfile::tempdir().unwrap();
        let source = Engine::open(source_dir.path()).unwrap();
        for (ts, id) in [(1, 7), (2, SEPARATE_TABLE_BASE + 7)] {
            let ts = Timestamp::from_raw(ts);
            let key = table(id);
            source.commit_group(ts, [(ts, key.as_slice(), Some(&b"new"[..]))], &[], crate::Durability::Buffered).unwrap();
        }
        let (view, spaces) = source.view();
        let snapshot = source.export(&view, &spaces, &[]).unwrap();

        let dir = tempfile::tempdir().unwrap();
        {
            let engine = Engine::open(dir.path()).unwrap();
            for (ts, id) in [(1, 8), (2, SEPARATE_TABLE_BASE + 8)] {
                let ts = Timestamp::from_raw(ts);
                let key = table(id);
                engine.commit_group(ts, [(ts, key.as_slice(), Some(&b"old"[..]))], &[], crate::Durability::Buffered).unwrap();
            }
            engine.persist().unwrap();
            let mut staging = engine.begin_staging().unwrap();
            engine.stage_chunk(&mut staging, &snapshot[..snapshot.len() - 4]).unwrap();
            engine.persist().unwrap();
        }
        let engine = Engine::open(dir.path()).unwrap();
        let spaces = engine.spaces();
        assert_eq!((spaces.data.iter().count(), spaces.separate.iter().count()), (1, 1));
        assert!(is_separate(&spaces.separate.iter().next().unwrap().key().unwrap()));
        // A new database is generation 0, so the install staged generation 1.
        for name in ["data.1", "separate.1"] {
            assert!(!engine.database().keyspace_exists(name), "{name} was removed");
        }
        engine.import(&snapshot).unwrap();
        let spaces = engine.spaces();
        assert_eq!((spaces.data.iter().count(), spaces.separate.iter().count()), (1, 1));
    }
}

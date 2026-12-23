//! The keyed rows as an index reader sees them (IX2-0): the driver's journal, as it last
//! published it, merged over the DB, as the driver's own reads merge it.

use std::collections::BTreeMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use dashd_store::{Cf, KvEngine, KvRead, StoreError};
use imbl::Vector;

use super::SubscriberError;
use super::data::{KeyValue, Row, RowClass, RowSchema};
use super::driver::read_err;
use crate::store::{GuardedEngine, GuardedRead};

/// A read's attempts before keyed DB writes under every one of them fail it.
const ATTEMPTS: u32 = 64;

/// The journal's keyed rows, one shared slice per entry, oldest first, and the count of the
/// commits and rewinds that have begun writing keyed rows to the DB.
#[derive(Debug, Default)]
pub(super) struct Published {
    db_epoch: u64,
    entries: Vector<Arc<Vec<Row>>>,
}

impl Published {
    /// The next snapshot: `edit` applied to the entries, the epoch kept.
    pub(super) fn next(&self, edit: impl FnOnce(&mut Vector<Arc<Vec<Row>>>)) -> Self {
        let mut entries = self.entries.clone();
        edit(&mut entries);
        Self {
            db_epoch: self.db_epoch,
            entries,
        }
    }

    /// The next snapshot before a keyed DB write: the same entries, the epoch bumped.
    pub(super) fn next_epoch(&self) -> Self {
        Self {
            db_epoch: self.db_epoch + 1,
            entries: self.entries.clone(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The journal's rows for `key` in `cf`, newest entry first: `Some` of the value, or of `None`
/// for a delete, when an entry holds the key.
fn journal_value<'a>(
    entries: impl DoubleEndedIterator<Item = &'a [Row]>,
    cf: Cf,
    key: &[u8],
) -> Option<Option<Vec<u8>>> {
    entries.rev().find_map(|rows| {
        rows.iter().rev().find(|r| r.cf() == cf && r.key() == key).map(|r| match r {
            Row::Put(_, _, v) => Some(v.clone()),
            Row::Delete(..) => None,
        })
    })
}

/// A point read: a keyed column family's journal value, else the DB's.
pub(super) fn merged_read<'a, E: KvEngine>(
    engine: &GuardedEngine<E>,
    keyed: bool,
    entries: impl DoubleEndedIterator<Item = &'a [Row]>,
    cf: Cf,
    key: &[u8],
) -> Result<Option<Vec<u8>>, SubscriberError> {
    if keyed && let Some(v) = journal_value(entries, cf, key) {
        return Ok(v);
    }
    engine.read(cf, key).map_err(|e| read_err(engine, e.store_error()))
}

/// The DB's rows with `prefix` (from `from` on and through `until`, if given), with a keyed column
/// family's journal rows applied oldest entry first, in key order. The DB scan stops at its first
/// key above `until`.
pub(super) fn merged_scan<'a, R: KvRead + GuardedRead>(
    reader: &R,
    keyed: bool,
    entries: impl Iterator<Item = &'a [Row]>,
    cf: Cf,
    prefix: &[u8],
    from: Option<&[u8]>,
    until: Option<&[u8]>,
) -> Result<Vec<KeyValue>, SubscriberError> {
    let mut rows: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    let below = |k: &[u8]| until.is_none_or(|u| k <= u);
    let in_range = |r: &Result<KeyValue, StoreError>| r.as_ref().map_or(true, |(k, _)| below(k));
    let mut add = |r: Result<KeyValue, _>| {
        let (k, v) = r.map_err(|e| read_err(reader.engine(), &e))?;
        rows.insert(k, Some(v));
        Ok::<_, SubscriberError>(())
    };
    match from {
        None => {
            KvRead::iter_prefix(reader, cf, prefix).take_while(in_range).try_for_each(&mut add)?
        }
        Some(from) => KvRead::iter_prefix_from(reader, cf, prefix, from)
            .take_while(in_range)
            .try_for_each(&mut add)?,
    }
    if keyed {
        let wanted = |k: &[u8]| k.starts_with(prefix) && from.is_none_or(|f| k >= f) && below(k);
        for r in entries.flatten().filter(|r| r.cf() == cf && wanted(r.key())) {
            let v = match r {
                Row::Put(_, _, v) => Some(v.clone()),
                Row::Delete(..) => None,
            };
            rows.insert(r.key().to_vec(), v);
        }
    }
    Ok(rows.into_iter().filter_map(|(k, v)| Some((k, v?))).collect())
}

/// An index reader's view of a subscriber's rows (IX2-0): a keyed column family's reads merge
/// the driver's journal, as last published, newest entry first, over the DB, as
/// [`SubscriberDriver::read`](super::SubscriberDriver::read) does; a journal delete hides the
/// DB's row. Every other column family reads the DB alone. The driver publishes an entry before
/// `best_block()` reports its block, and drops it only once a commit has made its rows durable or
/// a disconnect has removed them, so a block's keyed rows are readable here once `best_block()`
/// reports it.
///
/// Only a commit or a rewind writes keyed rows to the DB, and the driver bumps a DB epoch, kept
/// with the published journal, just before each of those writes. A keyed point read takes the
/// published journal, reads the DB, and is retried if the epoch moved in between, a bounded number
/// of times. A keyed scan instead takes a DB snapshot after loading the journal, rechecks the
/// epoch before scanning, and reads through that snapshot; the retry covers only the snapshot's
/// creation, however long the scan takes. When the epoch did not move, any keyed write the DB read
/// or snapshot saw began before the read took the journal. That journal is then the one published
/// after the write, or the one the write drains: a commit's drained entries hold the rows it
/// writes, so they merge to the same state over the DB before or after it, and a rewind finds the
/// journal already empty. A connect or an above-L disconnect changes only the journal, so a read
/// across one returns the state before it, with no retry.
///
/// A keyed scan pins its DB snapshot until the scan ends, and the DB keeps every row version the
/// snapshot can see until then. Each attempt also holds the journal it took until the attempt ends
/// (and through the scan for a winning attempt), so keyed journal rows can use one journal's worth
/// per read in flight beyond the journal the driver counts.
pub struct KeyedView<E> {
    engine: Arc<GuardedEngine<E>>,
    journal: Arc<ArcSwap<Published>>,
    schema: &'static RowSchema,
}

impl<E> Clone for KeyedView<E> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            journal: Arc::clone(&self.journal),
            schema: self.schema,
        }
    }
}

impl<E> std::fmt::Debug for KeyedView<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedView").field("entries", &self.journal.load().len()).finish()
    }
}

impl<E: KvEngine> KeyedView<E> {
    pub(super) fn new(
        engine: Arc<GuardedEngine<E>>,
        journal: Arc<ArcSwap<Published>>,
        schema: &'static RowSchema,
    ) -> Self {
        Self {
            engine,
            journal,
            schema,
        }
    }

    /// The subscriber's engine, for reads of the DB alone.
    pub fn engine(&self) -> &Arc<GuardedEngine<E>> {
        &self.engine
    }

    /// The row at `key` in `cf`.
    ///
    /// # Errors
    ///
    /// A store failure, or a keyed read the driver published under on every attempt.
    pub fn read(&self, cf: Cf, key: &[u8]) -> Result<Option<Vec<u8>>, SubscriberError> {
        if self.schema.class(cf) != RowClass::Keyed {
            return merged_read(&self.engine, false, std::iter::empty(), cf, key);
        }
        self.stable(|p| merged_read(&self.engine, true, p.entries.iter().map(|e| &e[..]), cf, key))
    }

    /// [`read`](Self::read) over a prefix, in key order.
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read).
    pub fn iter_prefix(&self, cf: Cf, prefix: &[u8]) -> Result<Vec<KeyValue>, SubscriberError> {
        self.scan(cf, prefix, None, None)
    }

    /// [`iter_prefix`](Self::iter_prefix)'s rows whose key is at least `from` and, with `until`,
    /// at most `until`, in key order. The DB scan stops at its first key above `until`.
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read).
    pub fn iter_range(
        &self,
        cf: Cf,
        prefix: &[u8],
        from: &[u8],
        until: Option<&[u8]>,
    ) -> Result<Vec<KeyValue>, SubscriberError> {
        self.scan(cf, prefix, Some(from), until)
    }

    fn scan(
        &self,
        cf: Cf,
        prefix: &[u8],
        from: Option<&[u8]>,
        until: Option<&[u8]>,
    ) -> Result<Vec<KeyValue>, SubscriberError> {
        if self.schema.class(cf) != RowClass::Keyed {
            return merged_scan(&*self.engine, false, std::iter::empty(), cf, prefix, from, until);
        }
        let (journal, snap) = self.stable(|p| Ok((p, self.engine.snapshot())))?;
        let entries = journal.entries.iter().map(|e| &e[..]);
        merged_scan(&snap, true, entries, cf, prefix, from, until)
    }

    /// `read` over one published journal, run again while the DB epoch when it returns differs
    /// from the journal's, at most [`ATTEMPTS`] times.
    fn stable<T>(
        &self,
        read: impl Fn(Arc<Published>) -> Result<T, SubscriberError>,
    ) -> Result<T, SubscriberError> {
        for _ in 0..ATTEMPTS {
            let journal = self.journal.load_full();
            let epoch = journal.db_epoch;
            let out = read(journal)?;
            if self.journal.load().db_epoch == epoch {
                return Ok(out);
            }
        }
        Err(SubscriberError::Data(format!(
            "a keyed read met a commit or rewind on each of {ATTEMPTS} attempts"
        )))
    }
}

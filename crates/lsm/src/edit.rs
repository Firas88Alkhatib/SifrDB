//! Manifest edits: their encoding (one WAL record each, crate docs), the pure decoder, and the state they build.

use alloc::{collections::BTreeMap, vec::Vec};

use wal::Position;

/// Longest key a table bound keeps; a longer smallest or largest key is cut to this many bytes ([`Bound`]).
pub const MAX_BOUND: usize = 256;

/// Highest level a table may have: L0 for flushes, compaction's outputs in `1..=MAX_LEVEL` (the bottom level).
pub const MAX_LEVEL: u8 = 6;

/// Fewest pages of a table (a data block, the index, the filter, the footer).
pub const MIN_TABLE_PAGES: u64 = 4;

/// Bytes of an encoded [`Edit::AddTable`] before its two bounds.
const ADD_FIXED: usize = 1 + 8 + 1 + 9 * 8 + 4;

/// Longest encoded edit: an [`Edit::AddTable`] with two full bounds.
pub const MAX_EDIT: usize = ADD_FIXED + 2 * (3 + MAX_BOUND);

const TAG_GENERATION: u8 = 1;
const TAG_ADD: u8 = 2;
const TAG_REMOVE: u8 = 3;
const TAG_CHECKPOINT: u8 = 4;
const TAG_NEXT_ID: u8 = 5;

/// Where recovery starts replaying the write-ahead log: the log is read from `position` (a durable batch boundary),
/// and its records with an LSN up to `lsn` are skipped, since the tables hold them. `position.next_lsn <= lsn + 1`:
/// no record after `lsn` lies before `position`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub position: Position,
    pub lsn: u64,
}

impl Checkpoint {
    /// A new log: replay everything.
    pub const GENESIS: Self = Self { position: Position::GENESIS, lsn: 0 };

    /// Whether the fields agree with each other (`next_lsn` in `1..=lsn + 1`).
    pub const fn is_consistent(&self) -> bool {
        self.position.next_lsn >= 1 && self.lsn < u64::MAX && self.position.next_lsn <= self.lsn + 1
    }
}

/// A run of whole pages of the table area (page 0 is the area's first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Extent {
    pub page: u64,
    pub pages: u64,
}

impl Extent {
    /// The first page past it (decoded and allocated extents never overflow).
    pub const fn end(&self) -> u64 {
        self.page + self.pages
    }

    /// Whether the two share a page.
    pub const fn overlaps(&self, other: &Extent) -> bool {
        self.page < other.end() && other.page < self.end()
    }
}

/// A table's smallest or largest key as the manifest keeps it: the key itself, or its first [`MAX_BOUND`] bytes
/// (`truncated`). As a lower bound a cut key is still `<=` every key of the table; as an upper bound every key of the
/// table is `<=` it or starts with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bound<'a> {
    pub key: &'a [u8],
    pub truncated: bool,
}

impl<'a> Bound<'a> {
    /// The bound of `key`: the key, cut to [`MAX_BOUND`] bytes.
    pub fn of(key: &'a [u8]) -> Self {
        if key.len() > MAX_BOUND {
            Bound { key: &key[..MAX_BOUND], truncated: true }
        } else {
            Bound { key, truncated: false }
        }
    }

    /// As the smallest key: `key` is below every key of the table.
    pub fn is_above(&self, key: &[u8]) -> bool {
        key < self.key
    }

    /// As the largest key: `key` is above every key of the table.
    pub fn is_below(&self, key: &[u8]) -> bool {
        key > self.key && !(self.truncated && key.starts_with(self.key))
    }
}

/// An owned [`Bound`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct OwnedBound {
    pub key: Vec<u8>,
    pub truncated: bool,
}

impl OwnedBound {
    pub fn as_bound(&self) -> Bound<'_> {
        Bound { key: &self.key, truncated: self.truncated }
    }
}

/// One table as the manifest records it ([`Edit::AddTable`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableEdit<'a> {
    /// The table's id (seeds its block CRCs; stored in its footer).
    pub id: u64,
    pub level: u8,
    /// Where it lies: exactly the table's pages (`footer.total_pages`).
    pub extent: Extent,
    pub entries: u64,
    pub tombstones: u64,
    pub min_lsn: u64,
    pub max_lsn: u64,
    /// Entries with an expiry, and their smallest and largest expiry (0 without any), as in the footer
    /// ([`sstable::expiry_counts_ok`]).
    pub expiring: u64,
    pub min_expiry: u64,
    pub max_expiry: u64,
    /// The footer page's CRC (its last 4 bytes): recovery checks the table on disk is this one.
    pub footer_crc: u32,
    pub smallest: Bound<'a>,
    pub largest: Bound<'a>,
}

/// An owned [`TableEdit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableMeta {
    pub id: u64,
    pub level: u8,
    pub extent: Extent,
    pub entries: u64,
    pub tombstones: u64,
    pub min_lsn: u64,
    pub max_lsn: u64,
    pub expiring: u64,
    pub min_expiry: u64,
    pub max_expiry: u64,
    pub footer_crc: u32,
    pub smallest: OwnedBound,
    pub largest: OwnedBound,
}

impl TableMeta {
    pub fn as_edit(&self) -> TableEdit<'_> {
        TableEdit {
            id: self.id,
            level: self.level,
            extent: self.extent,
            entries: self.entries,
            tombstones: self.tombstones,
            min_lsn: self.min_lsn,
            max_lsn: self.max_lsn,
            expiring: self.expiring,
            min_expiry: self.min_expiry,
            max_expiry: self.max_expiry,
            footer_crc: self.footer_crc,
            smallest: self.smallest.as_bound(),
            largest: self.largest.as_bound(),
        }
    }

    /// Copies an edit; `None` if the bounds cannot be allocated.
    pub fn from_edit(e: &TableEdit<'_>) -> Option<Self> {
        let own = |b: Bound<'_>| {
            let mut key = Vec::new();
            key.try_reserve_exact(b.key.len()).ok()?;
            key.extend_from_slice(b.key);
            Some(OwnedBound { key, truncated: b.truncated })
        };
        Some(TableMeta {
            id: e.id,
            level: e.level,
            extent: e.extent,
            entries: e.entries,
            tombstones: e.tombstones,
            min_lsn: e.min_lsn,
            max_lsn: e.max_lsn,
            expiring: e.expiring,
            min_expiry: e.min_expiry,
            max_expiry: e.max_expiry,
            footer_crc: e.footer_crc,
            smallest: own(e.smallest)?,
            largest: own(e.largest)?,
        })
    }

    /// Whether `key` lies within the table's bounds.
    pub fn may_hold(&self, key: &[u8]) -> bool {
        !self.smallest.as_bound().is_above(key) && !self.largest.as_bound().is_below(key)
    }
}

/// One change to the manifest's state (crate docs: encoding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit<'a> {
    /// The first record of a manifest half: its generation (at least 1).
    Generation(u64),
    AddTable(TableEdit<'a>),
    RemoveTable(u64),
    Checkpoint(Checkpoint),
    /// The next id a new table gets (never decreases).
    NextTableId(u64),
}

/// Why [`decode`] refused a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Shorter or longer than its tag's fields.
    Length,
    /// An unknown tag.
    Tag(u8),
    /// A field out of range; the text names the check.
    Field(&'static str),
}

/// Bytes `encode` writes for `e`.
pub fn encoded_len(e: &Edit<'_>) -> usize {
    match e {
        Edit::Generation(_) | Edit::RemoveTable(_) | Edit::NextTableId(_) => 9,
        Edit::Checkpoint(_) => 1 + 8 + 8 + 4 + 8,
        Edit::AddTable(t) => ADD_FIXED + 3 + t.smallest.key.len() + 3 + t.largest.key.len(),
    }
}

/// Appends the encoding of `e` (the caller reserved [`encoded_len`] bytes, so nothing reallocates).
pub fn encode(e: &Edit<'_>, out: &mut Vec<u8>) {
    match e {
        Edit::Generation(g) => {
            out.push(TAG_GENERATION);
            out.extend_from_slice(&g.to_le_bytes());
        }
        Edit::RemoveTable(id) => {
            out.push(TAG_REMOVE);
            out.extend_from_slice(&id.to_le_bytes());
        }
        Edit::NextTableId(id) => {
            out.push(TAG_NEXT_ID);
            out.extend_from_slice(&id.to_le_bytes());
        }
        Edit::Checkpoint(c) => {
            out.push(TAG_CHECKPOINT);
            out.extend_from_slice(&c.position.seq.to_le_bytes());
            out.extend_from_slice(&c.position.next_lsn.to_le_bytes());
            out.extend_from_slice(&c.position.chain.to_le_bytes());
            out.extend_from_slice(&c.lsn.to_le_bytes());
        }
        Edit::AddTable(t) => {
            out.push(TAG_ADD);
            out.extend_from_slice(&t.id.to_le_bytes());
            out.push(t.level);
            let counts = [t.entries, t.tombstones, t.min_lsn, t.max_lsn, t.expiring, t.min_expiry, t.max_expiry];
            for v in [t.extent.page, t.extent.pages].into_iter().chain(counts) {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(&t.footer_crc.to_le_bytes());
            for b in [t.smallest, t.largest] {
                out.push(u8::from(b.truncated));
                out.extend_from_slice(&(b.key.len() as u16).to_le_bytes());
                out.extend_from_slice(b.key);
            }
        }
    }
}

/// A cursor over a record's bytes; every read is bounds-checked.
struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.at.checked_add(n).ok_or(DecodeError::Length)?;
        let s = self.b.get(self.at..end).ok_or(DecodeError::Length)?;
        self.at = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        let s = self.bytes(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        let s = self.bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        let mut w = [0u8; 8];
        w.copy_from_slice(self.bytes(8)?);
        Ok(u64::from_le_bytes(w))
    }

    fn bound(&mut self) -> Result<Bound<'a>, DecodeError> {
        let flags = self.u8()?;
        let len = usize::from(self.u16()?);
        if flags > 1 || len > MAX_BOUND {
            return Err(DecodeError::Field("bound flags or length"));
        }
        let truncated = flags == 1;
        if truncated && len != MAX_BOUND {
            return Err(DecodeError::Field("a cut bound is exactly MAX_BOUND bytes"));
        }
        Ok(Bound { key: self.bytes(len)?, truncated })
    }
}

/// Decodes one record: the whole of `b` must be one well-formed edit. Never panics; checks every field's range
/// (crate docs), not the state it applies to ([`State::apply`]).
pub fn decode(b: &[u8]) -> Result<Edit<'_>, DecodeError> {
    let mut r = Reader { b, at: 0 };
    let tag = r.u8()?;
    let e = match tag {
        TAG_GENERATION => {
            let g = r.u64()?;
            if g == 0 {
                return Err(DecodeError::Field("generation 0"));
            }
            Edit::Generation(g)
        }
        TAG_REMOVE => Edit::RemoveTable(r.u64()?),
        TAG_NEXT_ID => {
            let id = r.u64()?;
            if id == 0 {
                return Err(DecodeError::Field("next table id 0"));
            }
            Edit::NextTableId(id)
        }
        TAG_CHECKPOINT => {
            let position = Position { seq: r.u64()?, next_lsn: r.u64()?, chain: r.u32()? };
            let c = Checkpoint { position, lsn: r.u64()? };
            if !c.is_consistent() {
                return Err(DecodeError::Field("checkpoint LSNs"));
            }
            Edit::Checkpoint(c)
        }
        TAG_ADD => {
            let id = r.u64()?;
            let level = r.u8()?;
            let extent = Extent { page: r.u64()?, pages: r.u64()? };
            let (entries, tombstones, min_lsn, max_lsn) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
            let (expiring, min_expiry, max_expiry) = (r.u64()?, r.u64()?, r.u64()?);
            let footer_crc = r.u32()?;
            let (smallest, largest) = (r.bound()?, r.bound()?);
            if level > MAX_LEVEL {
                return Err(DecodeError::Field("level"));
            }
            if extent.pages < MIN_TABLE_PAGES
                || extent.pages > u64::from(u32::MAX)
                || extent.page.checked_add(extent.pages).is_none()
            {
                return Err(DecodeError::Field("table extent"));
            }
            if entries == 0 || min_lsn > max_lsn {
                return Err(DecodeError::Field("table counts or LSN range"));
            }
            if !sstable::expiry_counts_ok(entries, tombstones, expiring, min_expiry, max_expiry) {
                return Err(DecodeError::Field("table tombstone and expiry counts or expiry range"));
            }
            if largest.is_below(smallest.key) {
                return Err(DecodeError::Field("smallest key above the largest"));
            }
            Edit::AddTable(TableEdit {
                id,
                level,
                extent,
                entries,
                tombstones,
                min_lsn,
                max_lsn,
                expiring,
                min_expiry,
                max_expiry,
                footer_crc,
                smallest,
                largest,
            })
        }
        t => return Err(DecodeError::Tag(t)),
    };
    if r.at != b.len() {
        return Err(DecodeError::Length);
    }
    Ok(e)
}

/// Why an edit does not apply to a [`State`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateError {
    /// [`Edit::Generation`] anywhere but first in a half.
    Generation,
    /// A table id already live, or not below the next table id.
    TableId(u64),
    /// Removing a table that is not live.
    NoTable(u64),
    /// A checkpoint before the current one.
    Checkpoint,
    /// A next table id below the current one.
    NextTableId,
    /// An extent outside the table area or overlapping a live table's.
    Extent(u64),
    OutOfMemory,
}

/// The manifest's state: what the edits so far add up to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    /// The generation of the half it was read from or will be written to (0: none yet).
    pub generation: u64,
    pub next_table_id: u64,
    pub checkpoint: Checkpoint,
    /// Live tables by id.
    pub(crate) tables: BTreeMap<u64, TableMeta>,
    /// The live tables' extents by first page (`page -> end`): the overlap check is one range query.
    pub(crate) by_page: BTreeMap<u64, u64>,
}

impl Default for State {
    fn default() -> Self {
        State {
            generation: 0,
            next_table_id: 1,
            checkpoint: Checkpoint::GENESIS,
            tables: BTreeMap::new(),
            by_page: BTreeMap::new(),
        }
    }
}

/// An edit (not a generation) in owned form, checked against a state ([`State::check`]) and applied once its
/// commit is durable ([`State::commit`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Add(TableMeta),
    Remove(u64),
    Checkpoint(Checkpoint),
    NextTableId(u64),
}

/// What undoes an applied [`Change`].
enum Undo {
    Added(u64),
    Removed(TableMeta),
    Checkpoint { old: Checkpoint, new: Checkpoint },
    NextTableId { old: u64, new: u64 },
}

impl Change {
    fn of(e: &Edit<'_>) -> Result<Self, StateError> {
        Ok(match *e {
            Edit::Generation(_) => return Err(StateError::Generation),
            Edit::AddTable(t) => Change::Add(TableMeta::from_edit(&t).ok_or(StateError::OutOfMemory)?),
            Edit::RemoveTable(id) => Change::Remove(id),
            Edit::Checkpoint(c) => Change::Checkpoint(c),
            Edit::NextTableId(id) => Change::NextTableId(id),
        })
    }
}

impl State {
    /// Live tables by id.
    pub fn tables(&self) -> &BTreeMap<u64, TableMeta> {
        &self.tables
    }

    /// Applies one edit (not a [`Edit::Generation`]). `table_pages`: pages of the table area, for the extent checks.
    /// A refused edit changes nothing. `O(log n)` in the live tables.
    pub fn apply(&mut self, e: &Edit<'_>, table_pages: u64) -> Result<(), StateError> {
        self.change(Change::of(e)?, table_pages).map(drop)
    }

    /// Whether `extent` overlaps a live table's: only the live extent starting last before its end can (live
    /// extents do not overlap each other).
    fn overlaps(&self, extent: Extent) -> bool {
        self.by_page.range(..extent.end()).next_back().is_some_and(|(_, &end)| end > extent.page)
    }

    fn change(&mut self, c: Change, table_pages: u64) -> Result<Undo, StateError> {
        Ok(match c {
            Change::Add(t) => {
                if t.id >= self.next_table_id || self.tables.contains_key(&t.id) {
                    return Err(StateError::TableId(t.id));
                }
                if t.extent.end() > table_pages || self.overlaps(t.extent) {
                    return Err(StateError::Extent(t.id));
                }
                let id = t.id;
                self.by_page.insert(t.extent.page, t.extent.end());
                self.tables.insert(id, t);
                Undo::Added(id)
            }
            Change::Remove(id) => {
                let t = self.tables.remove(&id).ok_or(StateError::NoTable(id))?;
                self.by_page.remove(&t.extent.page);
                Undo::Removed(t)
            }
            Change::Checkpoint(c) => {
                let cur = self.checkpoint;
                if c.position.seq < cur.position.seq || c.lsn < cur.lsn || c.position.next_lsn < cur.position.next_lsn {
                    return Err(StateError::Checkpoint);
                }
                self.checkpoint = c;
                Undo::Checkpoint { old: cur, new: c }
            }
            Change::NextTableId(id) => {
                if id < self.next_table_id {
                    return Err(StateError::NextTableId);
                }
                let old = self.next_table_id;
                self.next_table_id = id;
                Undo::NextTableId { old, new: id }
            }
        })
    }

    /// Reverts `u` (the last change applied) and returns the change it reverted.
    fn undo(&mut self, u: Undo) -> Change {
        match u {
            Undo::Added(id) => {
                // `Added` holds the id of a table `change` inserted, so both maps have it.
                let t = self.tables.remove(&id);
                if let Some(t) = &t {
                    self.by_page.remove(&t.extent.page);
                }
                t.map_or(Change::Remove(id), Change::Add)
            }
            Undo::Removed(t) => {
                let id = t.id;
                self.by_page.insert(t.extent.page, t.extent.end());
                self.tables.insert(id, t);
                Change::Remove(id)
            }
            Undo::Checkpoint { old, new } => {
                self.checkpoint = old;
                Change::Checkpoint(new)
            }
            Undo::NextTableId { old, new } => {
                self.next_table_id = old;
                Change::NextTableId(new)
            }
        }
    }

    /// Applies `edits` in order, runs `with` on the state they give, then reverts them: the state is unchanged
    /// (refused or not), and on success `with`'s result comes back with the edits as owned changes for
    /// [`commit`](Self::commit). `O(k log n)` for `k` edits: no copy of the state.
    pub(crate) fn check<R>(
        &mut self,
        edits: &[Edit<'_>],
        table_pages: u64,
        with: impl FnOnce(&State) -> R,
    ) -> Result<(R, Vec<Change>), StateError> {
        let mut undo = Vec::new();
        undo.try_reserve_exact(edits.len()).map_err(|_| StateError::OutOfMemory)?;
        let mut err = None;
        for e in edits {
            match Change::of(e).and_then(|c| self.change(c, table_pages)) {
                Ok(u) => undo.push(u),
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        let r = if err.is_none() { Some(with(self)) } else { None };
        // `undo` and `changes` have one slot per edit: the pushes below do not allocate.
        let mut changes = Vec::new();
        let reserved = changes.try_reserve_exact(undo.len()).is_ok();
        while let Some(u) = undo.pop() {
            let c = self.undo(u);
            if reserved {
                changes.push(c);
            }
        }
        changes.reverse();
        match (err, r) {
            (Some(e), _) => Err(e),
            (None, _) if !reserved => Err(StateError::OutOfMemory),
            (None, Some(r)) => Ok((r, changes)),
            (None, None) => Err(StateError::OutOfMemory),
        }
    }

    /// Applies changes [`check`](Self::check) accepted against this same state.
    pub(crate) fn commit(&mut self, changes: Vec<Change>, table_pages: u64) {
        for c in changes {
            let ok = self.change(c, table_pages).is_ok();
            debug_assert!(ok, "a checked change no longer applies");
        }
    }

    /// The edits of a snapshot of this state into a half of generation `generation`, in order: the generation, the
    /// next table id, the checkpoint, then every table.
    pub fn snapshot(&self, generation: u64) -> impl Iterator<Item = Edit<'_>> {
        [Edit::Generation(generation), Edit::NextTableId(self.next_table_id), Edit::Checkpoint(self.checkpoint)]
            .into_iter()
            .chain(self.tables.values().map(|t| Edit::AddTable(t.as_edit())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn table<'a>(smallest: Bound<'a>, largest: Bound<'a>) -> TableEdit<'a> {
        TableEdit {
            id: 7,
            level: 0,
            extent: Extent { page: 100, pages: 9 },
            entries: 50,
            tombstones: 3,
            min_lsn: 10,
            max_lsn: 60,
            expiring: 4,
            min_expiry: 1_800_000_000_000,
            max_expiry: u64::MAX,
            footer_crc: 0xDEAD_BEEF,
            smallest,
            largest,
        }
    }

    fn enc(e: &Edit<'_>) -> Vec<u8> {
        let mut v = Vec::new();
        encode(e, &mut v);
        assert_eq!(v.len(), encoded_len(e));
        v
    }

    #[test]
    fn every_edit_round_trips_and_every_prefix_or_extra_byte_is_refused() {
        let long = vec![b'z'; 300];
        let cp = Checkpoint { position: Position { seq: 5, next_lsn: 8, chain: 0xABCD }, lsn: 9 };
        let edits = [
            Edit::Generation(3),
            Edit::NextTableId(12),
            Edit::RemoveTable(0),
            Edit::Checkpoint(cp),
            Edit::Checkpoint(Checkpoint::GENESIS),
            Edit::AddTable(table(Bound::of(b"apple"), Bound::of(b"pear"))),
            Edit::AddTable(table(Bound::of(b""), Bound::of(&long))),
            Edit::AddTable(table(Bound::of(&long), Bound::of(&long))),
        ];
        for e in edits {
            let b = enc(&e);
            assert_eq!(decode(&b), Ok(e));
            for n in 0..b.len() {
                assert_eq!(decode(&b[..n]), Err(DecodeError::Length), "{e:?} cut to {n}");
            }
            let mut more = b.clone();
            more.push(0);
            assert_eq!(decode(&more), Err(DecodeError::Length));
        }
        assert!(enc(&Edit::AddTable(table(Bound::of(&long), Bound::of(&long)))).len() <= MAX_EDIT);
        assert_eq!(decode(&[9, 0, 0]), Err(DecodeError::Tag(9)));
        assert_eq!(decode(&[0]), Err(DecodeError::Tag(0)));
    }

    #[test]
    fn field_checks() {
        let ok = table(Bound::of(b"a"), Bound::of(b"b"));
        let bad = |e: Edit<'_>, what: &str| {
            assert!(matches!(decode(&enc(&e)), Err(DecodeError::Field(_))), "{what}: {e:?}");
        };
        bad(Edit::Generation(0), "generation 0");
        bad(Edit::NextTableId(0), "next id 0");
        let p = |seq, next_lsn| Position { seq, next_lsn, chain: 0 };
        bad(Edit::Checkpoint(Checkpoint { position: p(0, 0), lsn: 0 }), "next LSN 0");
        bad(Edit::Checkpoint(Checkpoint { position: p(0, 5), lsn: 3 }), "a gap between lsn and next_lsn");
        bad(Edit::Checkpoint(Checkpoint { position: p(0, 1), lsn: u64::MAX }), "lsn at the limit");
        bad(Edit::AddTable(TableEdit { level: MAX_LEVEL + 1, ..ok }), "level");
        bad(Edit::AddTable(TableEdit { extent: Extent { page: 0, pages: 3 }, ..ok }), "too few pages");
        bad(Edit::AddTable(TableEdit { extent: Extent { page: 0, pages: 1 << 32 }, ..ok }), "too many pages");
        bad(Edit::AddTable(TableEdit { extent: Extent { page: u64::MAX - 3, pages: 4 }, ..ok }), "overflow");
        let plain = TableEdit { expiring: 0, min_expiry: 0, max_expiry: 0, ..ok };
        bad(Edit::AddTable(TableEdit { entries: 0, tombstones: 0, ..plain }), "no entries");
        bad(Edit::AddTable(TableEdit { tombstones: 51, ..plain }), "tombstones");
        bad(Edit::AddTable(TableEdit { tombstones: 47, ..ok }), "tombstones and expiries");
        bad(Edit::AddTable(TableEdit { tombstones: u64::MAX, ..ok }), "tombstones and expiries overflow");
        bad(Edit::AddTable(TableEdit { expiring: 0, ..ok }), "an expiry range without expiries");
        bad(Edit::AddTable(TableEdit { max_expiry: 1, ..plain }), "a largest expiry without expiries");
        bad(Edit::AddTable(TableEdit { min_expiry: 0, ..ok }), "an expiry of 0");
        bad(Edit::AddTable(TableEdit { min_expiry: 9, max_expiry: 8, ..ok }), "smallest expiry above the largest");
        bad(Edit::AddTable(TableEdit { min_lsn: 61, ..ok }), "LSN range");
        bad(Edit::AddTable(TableEdit { smallest: Bound::of(b"c"), ..ok }), "smallest above largest");
        bad(Edit::AddTable(TableEdit { smallest: Bound { key: b"a", truncated: true }, ..ok }), "short cut bound");
        // Bound flags and length, which `encode` cannot write wrong: patch the bytes.
        let b = enc(&Edit::AddTable(ok));
        let mut t = b.clone();
        t[ADD_FIXED] = 2;
        assert!(matches!(decode(&t), Err(DecodeError::Field(_))), "flags");
        let mut t = b.clone();
        t[ADD_FIXED + 1..ADD_FIXED + 3].copy_from_slice(&257u16.to_le_bytes());
        assert!(decode(&t).is_err(), "length 257");
        // Valid edge values.
        let edge = TableEdit {
            extent: Extent { page: u64::MAX - u64::from(u32::MAX), pages: u64::from(u32::MAX) },
            tombstones: 46,
            min_expiry: u64::MAX,
            min_lsn: 60,
            level: MAX_LEVEL,
            ..ok
        };
        assert_eq!(decode(&enc(&Edit::AddTable(edge))), Ok(Edit::AddTable(edge)));
        // A cut largest bound covers keys that start with it.
        let long = vec![b'k'; 400];
        let cut = TableEdit { smallest: Bound::of(b"a"), largest: Bound::of(&long), ..ok };
        let meta = TableMeta::from_edit(&cut).unwrap();
        assert!(meta.may_hold(&long) && meta.may_hold(&long[..256]) && meta.may_hold(&[b'k'; 1000]));
        assert!(!meta.may_hold(b"l") && !meta.may_hold(b"") && meta.may_hold(b"a"));
        let cut_low =
            TableMeta::from_edit(&TableEdit { smallest: Bound::of(&long), largest: Bound::of(&long), ..ok }).unwrap();
        assert!(cut_low.may_hold(&long[..256]) && !cut_low.may_hold(&long[..255]));
    }

    /// Every level a compaction writes round-trips; one past the bottom is refused.
    #[test]
    fn levels_decode() {
        for level in 0..=MAX_LEVEL {
            let e = Edit::AddTable(TableEdit { level, ..table(Bound::of(b"a"), Bound::of(b"z")) });
            assert_eq!(decode(&enc(&e)), Ok(e));
        }
        let e = Edit::AddTable(TableEdit { level: MAX_LEVEL + 1, ..table(Bound::of(b"a"), Bound::of(b"z")) });
        assert_eq!(decode(&enc(&e)), Err(DecodeError::Field("level")));
    }

    #[test]
    fn state_rules() {
        let pages = 1000;
        let mut s = State::default();
        let t =
            |id, page| TableEdit { id, extent: Extent { page, pages: 10 }, ..table(Bound::of(b"a"), Bound::of(b"b")) };
        assert_eq!(s.apply(&Edit::AddTable(t(1, 0)), pages), Err(StateError::TableId(1)), "id not below next");
        s.apply(&Edit::NextTableId(5), pages).unwrap();
        assert_eq!(s.apply(&Edit::NextTableId(4), pages), Err(StateError::NextTableId));
        s.apply(&Edit::AddTable(t(1, 0)), pages).unwrap();
        assert_eq!(s.apply(&Edit::AddTable(t(1, 50)), pages), Err(StateError::TableId(1)), "duplicate");
        assert_eq!(s.apply(&Edit::AddTable(t(2, 9)), pages), Err(StateError::Extent(2)), "overlap");
        assert_eq!(s.apply(&Edit::AddTable(t(2, 991)), pages), Err(StateError::Extent(2)), "past the area");
        s.apply(&Edit::AddTable(t(2, 990)), pages).unwrap();
        assert_eq!(s.apply(&Edit::Generation(2), pages), Err(StateError::Generation));
        assert_eq!(s.apply(&Edit::RemoveTable(3), pages), Err(StateError::NoTable(3)));
        s.apply(&Edit::RemoveTable(1), pages).unwrap();
        s.apply(&Edit::AddTable(t(3, 0)), pages).unwrap();
        let cp = |seq, lsn| Checkpoint { position: Position { seq, next_lsn: lsn + 1, chain: 0 }, lsn };
        s.apply(&Edit::Checkpoint(cp(10, 20)), pages).unwrap();
        assert_eq!(s.apply(&Edit::Checkpoint(cp(9, 20)), pages), Err(StateError::Checkpoint));
        assert_eq!(s.apply(&Edit::Checkpoint(cp(10, 19)), pages), Err(StateError::Checkpoint));
        let before = s.clone();
        assert!(s.apply(&Edit::RemoveTable(1), pages).is_err());
        assert_eq!(s, before, "a refused edit changes nothing");
        // A snapshot rebuilds the same state.
        let mut r = State { generation: 4, ..State::default() };
        let snap: Vec<Edit<'_>> = s.snapshot(4).collect();
        assert_eq!(snap[0], Edit::Generation(4));
        for e in &snap[1..] {
            r.apply(e, pages).unwrap();
        }
        assert_eq!(r, State { generation: 4, ..s });
    }
}

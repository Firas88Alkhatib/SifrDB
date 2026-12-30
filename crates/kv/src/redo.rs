//! The key-value redo records a core writes to its write-ahead log (roadmap 6.2, ADR 0002) and replays at boot.
//!
//! A record is the data of one WAL record (`crates/wal` frames it with an LSN and a CRC). It describes the *result* of
//! a write, not the command: INCR, DECRBY, GETSET, SETNX and SETXX all log a `Set` of the value they left (physical
//! redo), so replay never re-evaluates a condition or parses an integer. APPEND logs an `Append` of the appended bytes
//! (replay appends them to the value the earlier records left, which is the value the owner appended to: records
//! replay in LSN order on the same core): logging the whole result would make repeated appends to a large value grow
//! the log quadratically. At recovery an `Append` whose key no replayed record wrote finds its base in the tables
//! ([`TableRead`], ADR 0010); INCR's absolute `Set` needs no base, so the format did not change for roadmap 7.3b. A
//! write that changes nothing (a refused NX/XX, a DEL of missing keys, a FLUSHALL of an empty store with nothing
//! below it) logs nothing. With older data below the memtables a `Del` leaves tombstones.
//!
//! Layout (integers little-endian):
//!
//! | record | bytes |
//! |---|---|
//! | `Set` | [`SET`], key length (`u32`), key, value (the rest) |
//! | `Append` | [`APPEND`], key length (`u32`), key, appended bytes (the rest) |
//! | `Del` | [`DEL`], then one or more (key length `u32`, key): the keys one DEL deleted on this core, one record (a multi-key DEL is atomic per core) |
//! | `FlushAll` | [`FLUSH_ALL`] |
//! | `SetMany` | [`SET_MANY`], then one or more (key length `u32`, value length `u32`, key, value): the pairs one MSET or MSETNX set on this core, in order (the last value of a repeated key wins) |
//!
//! [`decode`] checks every length against the record before anything is read: arbitrary bytes give an error, never a
//! panic.

use core::convert::Infallible;

use crate::{
    KvError, Store,
    exec::{NoTables, TableState},
};

/// Record tags (the first byte).
pub const SET: u8 = 1;
pub const APPEND: u8 = 2;
pub const DEL: u8 = 3;
pub const FLUSH_ALL: u8 = 4;
pub const SET_MANY: u8 = 5;

/// Bytes a record adds to its key and value: the tag and the key length.
pub const KEY_RECORD_OVERHEAD: usize = 1 + 4;
/// Bytes a `SetMany` record adds to each pair's key and value: the two lengths (the tag comes once more).
pub const PAIR_OVERHEAD: usize = 4 + 4;

/// A decoded record, borrowing the record's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redo<'a> {
    Set { key: &'a [u8], value: &'a [u8] },
    Append { key: &'a [u8], data: &'a [u8] },
    Del(DelKeys<'a>),
    FlushAll,
    SetMany(SetPairs<'a>),
}

/// The keys of a `Del` record (validated by [`decode`]: iterating cannot fail).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelKeys<'a>(&'a [u8]);

impl<'a> Iterator for DelKeys<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let (key, rest) = split_key(self.0)?;
        self.0 = rest;
        Some(key)
    }
}

/// The `(key, value)` pairs of a `SetMany` record (validated by [`decode`]: iterating cannot fail).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetPairs<'a>(&'a [u8]);

impl<'a> Iterator for SetPairs<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let (pair, rest) = split_pair(self.0)?;
        self.0 = rest;
        Some(pair)
    }
}

/// Why a record could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    UnknownTag(u8),
    /// A length runs past the record, a `Del` has no key, a `SetMany` no pair, or a `FlushAll` has trailing bytes.
    Malformed,
}

/// `(key, rest)` of `[len u32][key]rest`, if the length fits.
fn split_key(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = b.split_first_chunk::<4>()?;
    let len = usize::try_from(u32::from_le_bytes(*len)).ok()?;
    (len <= rest.len()).then(|| rest.split_at(len))
}

/// A `(key, value)` pair.
type Pair<'a> = (&'a [u8], &'a [u8]);

/// `((key, value), rest)` of `[key len u32][value len u32][key][value]rest`, if the lengths fit.
fn split_pair(b: &[u8]) -> Option<(Pair<'_>, &[u8])> {
    let (klen, rest) = b.split_first_chunk::<4>()?;
    let (vlen, rest) = rest.split_first_chunk::<4>()?;
    let klen = usize::try_from(u32::from_le_bytes(*klen)).ok()?;
    let vlen = usize::try_from(u32::from_le_bytes(*vlen)).ok()?;
    let (key, rest) = rest.split_at_checked(klen)?;
    let (value, rest) = rest.split_at_checked(vlen)?;
    Some(((key, value), rest))
}

/// Decodes one record (module docs).
pub fn decode(rec: &[u8]) -> Result<Redo<'_>, DecodeError> {
    let (&tag, body) = rec.split_first().ok_or(DecodeError::Empty)?;
    match tag {
        SET | APPEND => {
            let (key, rest) = split_key(body).ok_or(DecodeError::Malformed)?;
            Ok(if tag == SET { Redo::Set { key, value: rest } } else { Redo::Append { key, data: rest } })
        }
        DEL => {
            let mut b = body;
            if b.is_empty() {
                return Err(DecodeError::Malformed);
            }
            while !b.is_empty() {
                b = split_key(b).ok_or(DecodeError::Malformed)?.1;
            }
            Ok(Redo::Del(DelKeys(body)))
        }
        SET_MANY => {
            let mut b = body;
            if b.is_empty() {
                return Err(DecodeError::Malformed);
            }
            while !b.is_empty() {
                b = split_pair(b).ok_or(DecodeError::Malformed)?.1;
            }
            Ok(Redo::SetMany(SetPairs(body)))
        }
        FLUSH_ALL if body.is_empty() => Ok(Redo::FlushAll),
        FLUSH_ALL => Err(DecodeError::Malformed),
        other => Err(DecodeError::UnknownTag(other)),
    }
}

/// The lengths in front of a `SetMany` record's pair.
#[inline]
pub fn pair_header(key: &[u8], value: &[u8]) -> [u8; PAIR_OVERHEAD] {
    let mut h = [0; PAIR_OVERHEAD];
    h[..4].copy_from_slice(&key_len(key));
    h[4..].copy_from_slice(&key_len(value));
    h
}

/// The `[len u32]` of a key (or value) in a record. Both are at most a request long (far below 4 GiB).
#[inline]
pub fn key_len(key: &[u8]) -> [u8; 4] {
    debug_assert!(u32::try_from(key.len()).is_ok());
    (key.len() as u32).to_le_bytes()
}

/// Why a record could not be replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayError<E = Infallible> {
    Decode(DecodeError),
    /// The store refused the write (its cap, or the heap): the log holds more than the store may.
    Kv(KvError),
    /// A read of the tables (an APPEND's base) failed.
    Tables(E),
}

/// Reads a key's newest state in the tables at recovery, for a relative record (APPEND) whose base no memtable has
/// ([`Memtables::replay`](crate::Memtables::replay)): `lsm::replay`'s resolver, or [`NoTables`] when there are none.
pub trait TableRead {
    type Error;
    fn get(&mut self, key: &[u8]) -> Result<TableState<'_>, Self::Error>;
}

impl TableRead for NoTables {
    type Error = Infallible;

    fn get(&mut self, _: &[u8]) -> Result<TableState<'_>, Infallible> {
        Ok(TableState::Absent)
    }
}

impl<D: lsm::ReadDisk> TableRead for lsm::Resolver<'_, '_, D> {
    type Error = lsm::RecoverError<D::Error>;

    fn get(&mut self, key: &[u8]) -> Result<TableState<'_>, Self::Error> {
        Ok(match lsm::Resolver::get(self, key)? {
            lsm::Resolved::Value { data, .. } => TableState::Value(data),
            lsm::Resolved::Deleted => TableState::Deleted,
            lsm::Resolved::Absent => TableState::Absent,
        })
    }
}

impl Store {
    /// Applies one redo record to a store with nothing below it (`hash` gives a key's hash, the one the server routes
    /// with). On an error the store may hold part of a `Del` record's deletions or a `SetMany` record's pairs (the
    /// caller stops replaying anyway). [`Memtables::replay`](crate::Memtables::replay) is the form with tables below.
    pub fn replay(&mut self, rec: &[u8], hash: impl Fn(&[u8]) -> u64) -> Result<(), ReplayError> {
        match decode(rec).map_err(ReplayError::Decode)? {
            Redo::Set { key, value } => {
                self.set(hash(key), key, value, crate::Cond::Always).map_err(ReplayError::Kv)?;
            }
            Redo::Append { key, data } => {
                self.append(hash(key), key, data).map_err(ReplayError::Kv)?;
            }
            Redo::Del(keys) => {
                for key in keys {
                    self.del(hash(key), key);
                }
            }
            Redo::FlushAll => self.flush(),
            Redo::SetMany(pairs) => self.replay_pairs(pairs, hash).map_err(ReplayError::Kv)?,
        }
        Ok(())
    }

    /// Sets a `SetMany` record's pairs in order. The cap judges the end state only, as it judged the write
    /// (`Store::set_many_over`): a pair that grows the store before a later one shrinks it is not refused.
    pub(crate) fn replay_pairs(&mut self, pairs: SetPairs<'_>, hash: impl Fn(&[u8]) -> u64) -> Result<(), KvError> {
        let (cap, before) = (self.cap(), self.used());
        self.set_cap(usize::MAX);
        let mut r = Ok(());
        for (key, value) in pairs {
            r = self.set(hash(key), key, value, crate::Cond::Always).map(|_| ());
            if r.is_err() {
                break;
            }
        }
        self.set_cap(cap);
        r?;
        if self.used() > cap && self.used() > before { Err(KvError::Oom) } else { Ok(()) }
    }
}

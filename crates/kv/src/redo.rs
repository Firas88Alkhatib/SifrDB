//! The key-value redo records a core writes to its write-ahead log (roadmap 6.2, ADR 0002) and replays at boot.
//!
//! A record is the data of one WAL record (`crates/wal` frames it with an LSN and a CRC). It describes the *result* of
//! a write, not the command: INCR, DECRBY, GETSET, SETNX and SETXX all log a `Set` of the value they left (physical
//! redo), so replay never re-evaluates a condition or parses an integer. APPEND logs an `Append` of the appended bytes
//! (replay appends them to the value the earlier records left, which is the value the owner appended to: records
//! replay in LSN order on the same core): logging the whole result would make repeated appends to a large value grow
//! the log quadratically. A write that changes nothing (a refused NX/XX, a DEL of missing keys, a FLUSHALL of an empty
//! store) logs nothing.
//!
//! Layout (integers little-endian):
//!
//! | record | bytes |
//! |---|---|
//! | `Set` | [`SET`], key length (`u32`), key, value (the rest) |
//! | `Append` | [`APPEND`], key length (`u32`), key, appended bytes (the rest) |
//! | `Del` | [`DEL`], then one or more (key length `u32`, key): the keys one DEL deleted on this core, one record (a multi-key DEL is atomic per core) |
//! | `FlushAll` | [`FLUSH_ALL`] |
//!
//! [`decode`] checks every length against the record before anything is read: arbitrary bytes give an error, never a
//! panic.

use crate::{KvError, Store};

/// Record tags (the first byte).
pub const SET: u8 = 1;
pub const APPEND: u8 = 2;
pub const DEL: u8 = 3;
pub const FLUSH_ALL: u8 = 4;

/// Bytes a record adds to its key and value: the tag and the key length.
pub const KEY_RECORD_OVERHEAD: usize = 1 + 4;

/// A decoded record, borrowing the record's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redo<'a> {
    Set { key: &'a [u8], value: &'a [u8] },
    Append { key: &'a [u8], data: &'a [u8] },
    Del(DelKeys<'a>),
    FlushAll,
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

/// Why a record could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Empty,
    UnknownTag(u8),
    /// A key length runs past the record, a `Del` has no key, or a `FlushAll` has trailing bytes.
    Malformed,
}

/// `(key, rest)` of `[len u32][key]rest`, if the length fits.
fn split_key(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = b.split_first_chunk::<4>()?;
    let len = usize::try_from(u32::from_le_bytes(*len)).ok()?;
    (len <= rest.len()).then(|| rest.split_at(len))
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
        FLUSH_ALL if body.is_empty() => Ok(Redo::FlushAll),
        FLUSH_ALL => Err(DecodeError::Malformed),
        other => Err(DecodeError::UnknownTag(other)),
    }
}

/// The `[len u32]` of a key in a record. Keys are at most a request long (far below 4 GiB).
#[inline]
pub fn key_len(key: &[u8]) -> [u8; 4] {
    debug_assert!(u32::try_from(key.len()).is_ok());
    (key.len() as u32).to_le_bytes()
}

/// Why a record could not be replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayError {
    Decode(DecodeError),
    /// The store refused the write (its cap, or the heap): the log holds more than the store may.
    Kv(KvError),
}

impl Store {
    /// Applies one redo record (`hash` gives a key's hash, the one the server routes with). On an error the store may
    /// hold part of a `Del` record's deletions (each is a plain delete; the caller stops replaying anyway).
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
        }
        Ok(())
    }
}

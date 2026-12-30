//! The key-value redo records (`kv::redo`, roadmap 8.1b). The input is a flags byte (older data, the cap), the state
//! of the tables below, then records, each a `u16` length and its bytes (a length of `FREEZE`: the active store
//! freezes). `redo::decode` never panics and accepts only canonical encodings (a record built from what it returns is
//! the input); the records replayed in order (`Memtables::replay`) give what a map gives, tombstones and expiries
//! (restored, never judged) included, an APPEND and an `Expire` finding their base in a frozen store or in the tables;
//! with nothing below, `Store::replay` gives the same; and the cap refuses exactly the records that end past it.
//! Replay stops at the first record that does not decode or is refused, as recovery does.

#![no_main]

use std::{collections::BTreeMap, convert::Infallible};

use kv::{
    KvError, Memtables, Store,
    exec::TableState,
    redo::{self, APPEND, DEL, EXPIRE, FLUSH_ALL, Redo, ReplayError, SET, SET_EX, SET_MANY, TableRead},
};
use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::Reader;

/// What every key has in the tables below: nothing, a deletion, a value, or one with an expiry.
struct Below(u8);

impl Below {
    fn value(&self) -> Option<Val> {
        (self.0 >= 2).then(|| (b"base".to_vec(), self.expiry()))
    }

    fn expiry(&self) -> u64 {
        if self.0 == 3 { 9 } else { 0 }
    }
}

impl TableRead for Below {
    type Error = Infallible;

    fn get(&mut self, _: &[u8]) -> Result<TableState<'_>, Infallible> {
        Ok(match self.0 {
            0 => TableState::Absent,
            1 => TableState::Deleted,
            _ => TableState::Value { data: b"base", expiry: self.expiry() },
        })
    }
}

/// A weak hash: many collisions, so equality decides.
fn hash(key: &[u8]) -> u64 {
    key.iter().fold(key.len() as u64, |a, &b| a.wrapping_mul(31).wrapping_add(u64::from(b))) % 7
}

fn encode(r: &Redo<'_>) -> Vec<u8> {
    let one = |tag: u8, key: &[u8], rest: &[u8]| [&[tag][..], &redo::key_len(key), key, rest].concat();
    match *r {
        Redo::Set { key, value } => one(SET, key, value),
        Redo::Append { key, data } => one(APPEND, key, data),
        Redo::Del(keys) => {
            let mut out = vec![DEL];
            keys.for_each(|k| out.extend([&redo::key_len(k)[..], k].concat()));
            out
        }
        Redo::FlushAll => vec![FLUSH_ALL],
        Redo::SetEx { key, value, expiry } => {
            [&[SET_EX][..], &expiry.to_le_bytes(), &redo::key_len(key), key, value].concat()
        }
        Redo::Expire { key, expiry } => [&[EXPIRE][..], &expiry.to_le_bytes(), &redo::key_len(key), key].concat(),
        Redo::SetMany(pairs) => {
            let mut out = vec![SET_MANY];
            pairs.for_each(|(k, v)| out.extend([&redo::pair_header(k, v)[..], k, v].concat()));
            out
        }
    }
}

/// A value and its expiry.
type Val = (Vec<u8>, u64);
/// The active store's entries (`None`: a tombstone).
type Map = BTreeMap<Vec<u8>, Option<Val>>;

/// The value a relative record of `key` finds, wherever its newest copy is.
fn base(map: &Map, key: &[u8], older: bool, below: &Below, frozen: &[Map]) -> Option<Val> {
    match map.get(key).or_else(|| frozen.iter().rev().find_map(|f| f.get(key))) {
        Some(v) => v.clone(),
        None if older => below.value(),
        None => None,
    }
}

/// Applies `r` to the active store's `map`, over the `frozen` ones (oldest first) and, if `older`, the tables.
fn apply(map: &mut Map, r: &Redo<'_>, older: &mut bool, below: &Below, frozen: &mut Vec<Map>) {
    match *r {
        Redo::Set { key, value } => {
            map.insert(key.to_vec(), Some((value.to_vec(), 0)));
        }
        Redo::SetEx { key, value, expiry } => {
            assert_ne!(expiry, 0);
            map.insert(key.to_vec(), Some((value.to_vec(), expiry)));
        }
        Redo::Expire { key, expiry } => {
            if let Some((v, _)) = base(map, key, *older, below, frozen) {
                map.insert(key.to_vec(), Some((v, expiry)));
            }
        }
        Redo::Append { key, data } => {
            let (base, expiry) = base(map, key, *older, below, frozen).unwrap_or_default();
            map.insert(key.to_vec(), Some(([&base[..], data].concat(), expiry)));
        }
        Redo::Del(keys) => {
            for k in keys {
                if *older {
                    map.insert(k.to_vec(), None);
                } else {
                    map.remove(k);
                }
            }
        }
        Redo::FlushAll => {
            map.clear();
            frozen.clear();
            *older = false;
        }
        Redo::SetMany(pairs) => {
            for (k, v) in pairs {
                map.insert(k.to_vec(), Some((v.to_vec(), 0)));
            }
        }
    }
}

/// The record length that stands for a freeze of the active store (no bytes follow).
const FREEZE: u16 = u16::MAX;

fuzz_target!(|data: &[u8]| {
    let mut r = Reader::new(data);
    let flags = r.u8();
    let mut older = flags & 1 != 0;
    let cap = [usize::MAX, 200, 600, 4000][usize::from(flags >> 1 & 3)];
    let mut below = Below(r.u8() % 4);
    let mut mem = Memtables::new(cap);
    mem.set_tables(older);
    // The same without a cap: what each record leaves charged, which decides whether the cap refuses it.
    let mut free = Memtables::new(usize::MAX);
    free.set_tables(older);
    // While nothing is below, `Store::replay` gives the same as `Memtables::replay`.
    let mut store = (!older).then(|| Store::new(cap));
    let mut map = Map::new();
    let mut frozen: Vec<Map> = Vec::new();
    let mut lsn = 0;
    while !r.is_empty() {
        let n = r.u16();
        if n == FREEZE {
            if mem.freeze().is_ok() {
                free.freeze().expect("as many frozen stores");
                frozen.push(std::mem::take(&mut map));
                older = true;
                store = None;
            }
            continue;
        }
        let rec = r.bytes(usize::from(n));
        lsn += 1;
        let before = mem.active().used();
        assert_eq!(before, free.active().used());
        let replayed = mem.replay(lsn, rec, hash, &mut below);
        let d = match redo::decode(rec) {
            Ok(d) => d,
            Err(e) => {
                assert_eq!(replayed, Err(ReplayError::Decode(e)));
                break;
            }
        };
        assert_eq!(encode(&d), rec, "not canonical");
        if let Some(s) = &mut store {
            assert_eq!(s.replay(rec, hash), replayed);
        }
        free.replay(lsn, rec, hash, &mut below).expect("a record that decodes replays without a cap");
        let after = free.active().used();
        // Refused exactly if the record leaves the store larger than before and over the cap, whatever its pairs did
        // on the way. (A DEL's tombstones are judged one by one.)
        let over = after > cap && after > before;
        match replayed {
            Ok(()) => assert!(!over, "a record past the cap: {before} to {after} of {cap}"),
            Err(e) => {
                assert_eq!(e, ReplayError::Kv(KvError::Oom));
                assert!(over || matches!(d, Redo::Del(_)), "refused within the cap: {before} to {after} of {cap}");
                if !matches!(d, Redo::Del(_) | Redo::SetMany(_)) {
                    assert_eq!(entries(mem.active()), map, "a refused record changed the store");
                }
                // Recovery stops here.
                return;
            }
        }
        apply(&mut map, &d, &mut older, &below, &mut frozen);
    }
    assert_eq!(entries(mem.active()), map);
    assert_eq!(mem.frozen().iter().map(|f| entries(f)).collect::<Vec<_>>(), frozen);
    if let Some(s) = &store {
        assert_eq!(entries(s), map);
    }
});

fn entries(s: &Store) -> Map {
    s.iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| (v.as_slice().to_vec(), v.expiry())))).collect()
}

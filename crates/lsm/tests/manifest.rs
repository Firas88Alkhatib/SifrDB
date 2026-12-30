//! The manifest's decoder and region under corruption: random and mutated records never panic and decode only to
//! canonical edits; a damaged manifest region recovers to a state some commit made durable, or is refused.

mod common;

use common::*;
use lsm::{Bound, Checkpoint, Edit, Extent, TableEdit, decode, encode, encoded_len};
use proptest::prelude::*;
use wal::Position;

fn arb_edit() -> impl Strategy<Value = (u8, [u64; 8], u32, Vec<u8>, Vec<u8>)> {
    (
        0u8..5,
        any::<[u64; 8]>(),
        any::<u32>(),
        prop::collection::vec(any::<u8>(), 0..300),
        prop::collection::vec(any::<u8>(), 0..300),
    )
}

/// An edit from raw parts, clamped to the valid ranges.
fn build<'a>(tag: u8, v: [u64; 8], c: u32, a: &'a [u8], b: &'a [u8]) -> Edit<'a> {
    match tag {
        0 => Edit::Generation(v[0].max(1)),
        1 => Edit::RemoveTable(v[0]),
        2 => Edit::NextTableId(v[0].max(1)),
        3 => {
            let lsn = v[1] % (u64::MAX - 1);
            Checkpoint { position: Position { seq: v[0], next_lsn: (v[2] % (lsn + 1)) + 1, chain: c }, lsn }.into_edit()
        }
        _ => {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let entries = v[2].max(1);
            let (min, max) = (v[4].min(v[5]), v[4].max(v[5]));
            let tombstones = v[3] % (entries + 1);
            // None, all the rest, or some of the other entries expire.
            let expiring = match c % 3 {
                0 => 0,
                1 => entries - tombstones,
                _ => v[5] % (entries - tombstones).saturating_add(1).max(1),
            };
            let (x, y) = (v[6].max(1), v[7].max(1));
            let (min_expiry, max_expiry) = if expiring == 0 { (0, 0) } else { (x.min(y), x.max(y)) };
            let pages = (v[1] % u64::from(u32::MAX)).max(4);
            Edit::AddTable(TableEdit {
                id: v[0],
                level: (v[7] % 7) as u8,
                extent: Extent { page: v[6] % (u64::MAX - pages), pages },
                entries,
                tombstones,
                min_lsn: min,
                max_lsn: max,
                expiring,
                min_expiry,
                max_expiry,
                footer_crc: c,
                smallest: Bound::of(lo),
                largest: Bound::of(hi),
            })
        }
    }
}

trait IntoEdit {
    fn into_edit(self) -> Edit<'static>;
}

impl IntoEdit for Checkpoint {
    fn into_edit(self) -> Edit<'static> {
        Edit::Checkpoint(self)
    }
}

fn enc(e: &Edit<'_>) -> Vec<u8> {
    let mut v = Vec::new();
    encode(e, &mut v);
    v
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, ..ProptestConfig::default() })]

    /// Valid edits round trip.
    #[test]
    fn valid_edits_round_trip((tag, v, c, a, b) in arb_edit()) {
        let e = build(tag, v, c, &a, &b);
        let bytes = enc(&e);
        prop_assert_eq!(bytes.len(), encoded_len(&e));
        prop_assert_eq!(decode(&bytes), Ok(e));
    }

    /// Any byte changed, inserted or removed in a valid record: an error, or an edit that encodes back to exactly
    /// the mutated bytes (the decoder accepts only canonical encodings, so nothing is misread silently as another
    /// record shape).
    #[test]
    fn mutated_records_decode_canonically_or_not_at_all(
        (tag, v, c, a, b) in arb_edit(), at in any::<prop::sample::Index>(), byte: u8, how in 0u8..3,
    ) {
        let mut bytes = enc(&build(tag, v, c, &a, &b));
        let i = at.index(bytes.len());
        match how {
            0 => bytes[i] = byte,
            1 => bytes.insert(i, byte),
            _ => { bytes.remove(i); }
        }
        if let Ok(e) = decode(&bytes) {
            prop_assert_eq!(enc(&e), bytes);
        }
    }

    /// Random bytes never panic, and decode only canonically.
    #[test]
    fn random_bytes(bytes in prop::collection::vec(any::<u8>(), 0..700)) {
        if let Ok(e) = decode(&bytes) {
            prop_assert_eq!(enc(&e), bytes);
        }
    }
}

/// Builds a database with commits in both halves (snapshots included) and returns it with the manifest state after
/// each commit.
fn history() -> (lsm::Config, Db, Vec<lsm::State>) {
    let cfg = config(layout(6, 64, 1024));
    let mut db = Db::format(cfg);
    let mut m = Model::default();
    let mut states = vec![lsm::State::default()];
    for v in 0..9u64 {
        for k in 0..3 {
            m.write(&mut db, &key(v * 3 + k), Some(&value(k, v, 100))).unwrap();
        }
        db.flush().unwrap();
        states.push(db.engine.manifest().state().clone());
    }
    assert!(db.engine.manifest().commits().1 >= 2, "snapshots: {:?}", db.engine.manifest().commits());
    (cfg, db, states)
}

/// Every single bit flip in the manifest region: recovery refuses, or finds the state of some durable commit
/// (damage to the newest commit of a half reads as a torn write, as in the log), never a state no commit made.
#[test]
fn bit_flips_in_the_manifest_region() {
    let (cfg, db, states) = history();
    let l = cfg.layout;
    let start = l.manifest.start as usize * BLOCK;
    let end = l.manifest.end() as usize * BLOCK;
    let (mut refused, mut older, mut same) = (0, 0, 0);
    let mut rng = Rng(5);
    // Every byte of the written pages; a bit chosen per byte.
    let image = db.disk.view().to_vec();
    for at in start..end {
        if image[at..].first() == Some(&0) && rng.below(16) != 0 {
            continue;
        }
        let mut img = image.clone();
        img[at] ^= 1 << rng.below(8);
        let mut d = SimDisk::from_image(img);
        match lsm::recover(cfg, WAL_BATCH, &mut d) {
            Err(_) => refused += 1,
            Ok(r) => {
                let s = r.engine.manifest().state();
                let i = states.iter().position(|x| x.tables() == s.tables() && x.checkpoint == s.checkpoint);
                assert!(i.is_some(), "byte {at}: a state no commit made: {s:?}");
                if i == Some(states.len() - 1) { same += 1 } else { older += 1 }
            }
        }
    }
    eprintln!("bit flips: {refused} refused, {older} read an older commit, {same} unchanged (stale or unused bytes)");
    assert!(refused > 0 && same > 0);
}

/// Random damage to whole pages of the manifest (zeroed, random, swapped halves): never a panic, never an invented
/// state.
#[test]
fn page_damage_in_the_manifest_region() {
    let (cfg, db, states) = history();
    let l = cfg.layout;
    let pages = l.manifest_pages() as usize;
    let base = l.manifest.start as usize * BLOCK;
    let mut rng = Rng(9);
    for _ in 0..400 {
        let mut img = db.disk.view().to_vec();
        for _ in 0..1 + rng.below(3) {
            let p = rng.below(pages as u64) as usize;
            let page = &mut img[base + p * PAGE..base + (p + 1) * PAGE];
            match rng.below(3) {
                0 => page.fill(0),
                1 => page.iter_mut().for_each(|b| *b = rng.next() as u8),
                _ => {
                    let q = rng.below(pages as u64) as usize;
                    let other = db.disk.view()[base + q * PAGE..base + (q + 1) * PAGE].to_vec();
                    page.copy_from_slice(&other);
                }
            }
        }
        let mut d = SimDisk::from_image(img);
        if let Ok(r) = lsm::recover(cfg, WAL_BATCH, &mut d) {
            let s = r.engine.manifest().state();
            assert!(states.iter().any(|x| x.tables() == s.tables() && x.checkpoint == s.checkpoint), "invented: {s:?}");
        }
    }
}

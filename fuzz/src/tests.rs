//! Tests of the helpers, and the seed corpus generator.

use super::*;

#[test]
fn page_images_round_trip() {
    let mut image = vec![0u8; 2 * PAGE];
    image[..5].copy_from_slice(b"hello");
    image[PAGE - 3..PAGE].copy_from_slice(b"end");
    image[PAGE + 100] = 7;
    let enc = encode_pages(&image);
    assert!(enc.len() < 140, "{} bytes", enc.len());
    assert_eq!(pages(&mut Reader::new(&enc), 4), image);
}

#[test]
fn entries_round_trip() {
    let e: [(&[u8], ValRef<'_>); 4] =
        [(b"a", Some((b"1", None))), (b"b", None), (b"c", Some((b"", Some(u64::MAX)))), (b"d", Some((b"2", Some(1))))];
    let got = split_entries(&mut Reader::new(&join_entries(&e)), 100);
    let want: Entries = e.iter().map(|(k, v)| (k.to_vec(), v.map(|(v, e)| (v.to_vec(), e)))).collect();
    assert_eq!(got, want);
}

/// A small table built by `sstable::Builder` (two data blocks: a large value gets its own).
fn seed_table() -> Vec<u8> {
    use sstable::{Builder, Lookup, Options};
    let mut out = Vec::new();
    let mut b = Builder::new(Options { restart_interval: 2, ..Options::new(7, 8, Crc32c::SOFTWARE) }).unwrap();
    let big = vec![b'v'; 5000];
    let entries: [(&[u8], Lookup<'_>); 5] = [
        (b"apple", Lookup::Value { data: b"red", expiry: 1_800_000_000_000 }),
        (b"apricot", Lookup::Deleted),
        (b"banana", Lookup::plain(b"")),
        (b"bandana", Lookup::Value { data: &big, expiry: 1 }),
        (b"cherry", Lookup::plain(b"dark")),
    ];
    for (k, v) in entries {
        b.add(&mut out, k, v).unwrap();
    }
    b.finish(&mut out, 1, 9).unwrap();
    out
}

/// A WAL region of `region` 512-byte sectors holding two batches written by `wal::Writer`.
fn seed_wal(region: u64) -> Vec<u8> {
    use wal::{Config, Resume, Writer};
    let cfg = Config::new(512, region, 2, 0x51F2_DB00, Crc32c::SOFTWARE).unwrap();
    let mut w = Writer::new(cfg, [vec![0u8; 1024], vec![0u8; 1024]], Resume::FRESH).unwrap();
    let mut disk = vec![0u8; region as usize * 512];
    for batch in [&[&b"SET k v"[..], b"DEL k"][..], &[&[7u8; 600][..]]] {
        for rec in batch {
            w.append(rec).unwrap();
        }
        w.seal().unwrap().unwrap();
        let (sealed, buf) = w.in_flight().unwrap();
        for run in sealed.runs() {
            let (from, n) = (run.first as usize * 512, run.sectors as usize * 512);
            disk[run.slot as usize * 512..][..n].copy_from_slice(&buf[from..from + n]);
        }
        w.complete().unwrap();
    }
    disk
}

/// Seeds of `lsm_manifest`: one encoded table edit (mode 0); a half of two batches of valid edits (mode 1).
fn seed_manifest() -> Vec<Vec<u8>> {
    use lsm::{Bound, Checkpoint, Edit, Extent, TableEdit, encode};
    let enc = |e: Edit<'_>| {
        let mut v = Vec::new();
        encode(&e, &mut v);
        v
    };
    let table = Edit::AddTable(TableEdit {
        id: 1,
        level: 0,
        extent: Extent { page: 0, pages: 4 },
        entries: 3,
        tombstones: 1,
        min_lsn: 1,
        max_lsn: 2,
        expiring: 2,
        min_expiry: 5,
        max_expiry: 1_800_000_000_000,
        footer_crc: 0x1234_5678,
        smallest: Bound::of(b"apple"),
        largest: Bound::of(b"pear"),
    });
    let mut single = vec![0u8];
    single.extend_from_slice(&enc(table));
    // Mode 1, half 0, generation 2; a batch of the generation and two edits, then a batch of one.
    let mut half = vec![1u8, 0, 2, 2];
    for e in [Edit::NextTableId(5), Edit::Checkpoint(Checkpoint::GENESIS)] {
        let b = enc(e);
        half.extend_from_slice(&(b.len() as u16).to_le_bytes());
        half.extend_from_slice(&b);
    }
    half.push(0);
    let b = enc(Edit::RemoveTable(3));
    half.extend_from_slice(&(b.len() as u16).to_le_bytes());
    half.extend_from_slice(&b);
    vec![single, half]
}

/// `kv_redo`: every kind of record (SetMany with a repeated key and an empty value, before and after an APPEND and a
/// DEL of its keys; SetEx and Expire before and after an APPEND, a Set and a DEL) with nothing below and over a value
/// in the tables, with and without an expiry; and a SetMany whose last length runs past it.
fn seed_redo() -> Vec<Vec<u8>> {
    let field = |b: &[u8]| [&(b.len() as u32).to_le_bytes()[..], b].concat();
    let one = |tag: u8, key: &[u8], rest: &[u8]| [&[tag][..], &field(key), rest].concat();
    let many = |pairs: &[(&[u8], &[u8])]| {
        let mut rec = vec![5u8];
        for (k, v) in pairs {
            rec.extend_from_slice(&(k.len() as u32).to_le_bytes());
            rec.extend_from_slice(&(v.len() as u32).to_le_bytes());
            rec.extend_from_slice(k);
            rec.extend_from_slice(v);
        }
        rec
    };
    let input = |flags: [u8; 2], records: &[Vec<u8>]| {
        let mut out = flags.to_vec();
        for r in records {
            out.extend_from_slice(&(r.len() as u16).to_le_bytes());
            out.extend_from_slice(r);
        }
        out
    };
    let records = [
        one(1, b"a", b"1"),
        many(&[(b"a", b"2"), (b"b", b""), (b"a", b"33")]),
        one(2, b"b", b"tail"),
        one(2, b"c", b"new"),
        [&[3u8][..], &field(b"a"), &field(b"c")].concat(),
        many(&[(b"c", b"again")]),
    ];
    let mut flushed = records.to_vec();
    flushed.insert(3, vec![4]);
    let mut torn = many(&[(b"k", b"v"), (b"l", b"w")]);
    torn.pop();
    // A cap of 200: a pair past it on the way, the end within; then an APPEND over a frozen value, and one too many.
    let big = [b'v'; 150];
    let mut capped = input([2, 0], &[many(&[(b"a", &big), (b"b", &big), (b"a", b""), (b"b", b"")])]);
    capped.extend_from_slice(&u16::MAX.to_le_bytes());
    capped.extend_from_slice(&input([0, 0], &[one(2, b"a", b"more"), many(&[(b"c", &big), (b"d", &big)])])[2..]);
    let ex =
        |tag: u8, expiry: u64, key: &[u8], rest: &[u8]| [&[tag][..], &expiry.to_le_bytes(), &field(key), rest].concat();
    let expiring = [
        ex(6, 5, b"a", b"1"),
        one(2, b"a", b"+"),
        ex(7, 1 << 40, b"a", b""),
        ex(7, 7, b"b", b""),
        one(2, b"b", b"+"),
        ex(7, 0, b"b", b""),
        one(2, b"c", b"+"),
        one(1, b"a", b"2"),
        [&[3u8][..], &field(b"b")].concat(),
        ex(7, 7, b"b", b""),
        ex(6, 8, b"b", b"again"),
    ];
    // An Expire over a frozen value.
    let mut frozen = input([0, 0], &[ex(6, 5, b"a", b"1")]);
    frozen.extend_from_slice(&u16::MAX.to_le_bytes());
    frozen.extend_from_slice(&input([0, 0], &[ex(7, 6, b"a", b""), ex(6, 0, b"a", b"zero")])[2..]);
    vec![
        input([0, 0], &records),
        input([1, 2], &flushed),
        input([1, 1], &[one(1, b"k", b"x"), torn]),
        capped,
        input([0, 0], &expiring),
        input([1, 3], &expiring),
        frozen,
    ]
}

/// The seed corpus, per target.
fn seeds() -> Vec<(&'static str, Vec<Vec<u8>>)> {
    let table = seed_table();
    let footer = &table[table.len() - PAGE..];
    let f = sstable::Footer::decode(Crc32c::SOFTWARE, footer).unwrap();
    let mut first_block = table[..PAGE].to_vec();
    let index = table[f.index.range()].to_vec();
    let filter = table[f.filter.range()].to_vec();
    // Mode 0 (CRC fixed), then the target's header bytes, then the page image.
    let with = |header: &[u8], image: &[u8]| [header, &encode_pages(image)].concat();
    let blocks = |i: usize, img: &[u8]| {
        let (_, h) = sstable::Table::open(Crc32c::SOFTWARE, &table).unwrap().index().entry(i).unwrap();
        with(&[0, h.page as u8, 3, b'b', b'a', b'n'], &img[h.range()])
    };
    first_block.truncate(PAGE);
    let mut idx_header = vec![4u8, f.data_blocks as u8, 0];
    idx_header.extend_from_slice(&f.data_pages.to_le_bytes());
    idx_header.extend_from_slice(&[1, b'c']);
    let mut filter_header = vec![0u8];
    filter_header.extend_from_slice(&(f.bloom_blocks as u16).to_le_bytes());
    filter_header.push(f.bloom_k);
    filter_header.extend_from_slice(&f.hash_seed.to_le_bytes());
    filter_header.extend_from_slice(&[5, b'a', b'p', b'p', b'l', b'e']);

    let mut sb = vec![0u8; PAGE];
    let g = wal::superblock::Geometry { core: 1, cores: 4, block_size: 512, range_blocks: 1 << 19 };
    wal::superblock::Superblock::new(g, 0x5EED, 0xABCD).unwrap().encode(Crc32c::SOFTWARE, &mut sb);

    let region = 8;
    let wal = seed_wal(region);
    // wal_recover: 512-byte sectors, `region` slots, batch 2, every fix-up, then the region.
    let recover_header = [0u8, region as u8 - 1, 1, 0x0F];
    let entries = join_entries(&[
        (b"a", Some((b"1", None))),
        (b"ab", None),
        (b"b", Some((b"xyz", Some(1_800_000_000_000)))),
        (b"c", Some((b"", Some(1)))),
    ]);
    let mut big = entries.clone();
    big.extend_from_slice(&[0, 1, b'd', 255, 0x20, 0x10]);

    let mut identify = vec![0u8; PAGE];
    identify[0] = 0x10; // NSZE 16
    identify[8] = 0x10;
    identify[512] = 0x66; // SQES
    identify[513] = 0x44; // CQES
    identify[516] = 1; // NN
    identify[128 + 2] = 9; // LBA format 0: 512 bytes
    let mut tcp = vec![0u8; 54];
    tcp[12..14].copy_from_slice(&[0x08, 0x00]);
    tcp[14] = 0x45;
    tcp[16..18].copy_from_slice(&40u16.to_be_bytes());
    tcp[23] = 6;
    tcp[26..34].copy_from_slice(&[10, 0, 2, 2, 10, 0, 2, 15]);
    tcp[34..38].copy_from_slice(&[0xC0, 0x00, 0x18, 0xEB]);
    let mut arp = vec![0u8; 42];
    arp[12..22].copy_from_slice(&[0x08, 0x06, 0, 1, 0x08, 0x00, 6, 4, 0, 2]);

    vec![
        (
            "resp_parse",
            vec![
                b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$5\r\nvalue\r\n*1\r\n$4\r\nPING\r\n".to_vec(),
                b"SET \"a\\x41b\" 'c d'\r\nGET k\n".to_vec(),
                b"*0\r\n*-1\r\n\r\n*2\r\n$3\r\nGET\r\n$1\r\n".to_vec(),
            ],
        ),
        ("wal_superblock", vec![with(&[0], &sb), with(&[1], &sb)]),
        ("wal_recover", vec![[&recover_header[..], &wal].concat()]),
        ("wal_log", vec![vec![0, 10, 1, 0, 0, 40, 0, 0, 0, 200, 0, 1, 5, 0, 0, 3, 7, 1, 0, 0, 2, 0, 0, 1, 2, 3, 0, 1]]),
        ("sstable_footer", vec![with(&[0], footer)]),
        ("sstable_block", vec![blocks(0, &table), blocks(1, &table)]),
        ("sstable_index", vec![with(&idx_header, &index)]),
        ("sstable_filter", vec![with(&filter_header, &filter)]),
        ("sstable_table", vec![with(&[0, 6, b'c', b'h', b'e', b'r', b'r', b'y'], &table)]),
        (
            "sstable_diff",
            vec![
                [&[0u8, 9, 8][..], &[0; 16], &[1, 2, b'a', b'b'], &entries].concat(),
                [&[3u8, 9, 2][..], &[1; 16], &[0], &big].concat(),
            ],
        ),
        ("lsm_manifest", seed_manifest()),
        ("netcfg_parse", vec![b"10.0.3.2/24 10.0.3.1".to_vec(), b" 192.168.1.1/31\t192.168.1.0\n".to_vec()]),
        ("nvme_identify", vec![with(&[], &identify)]),
        ("steer_classify", vec![tcp, arp]),
        ("kv_redo", seed_redo()),
    ]
}

/// Every target with a `[[bin]]` in Cargo.toml has seeds, and the seeds are what `seeds()` makes (regenerate with
/// `cargo test --manifest-path fuzz/Cargo.toml -- --ignored write_seeds`).
#[test]
fn seed_corpus_is_current() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    let bins: Vec<&str> = manifest
        .lines()
        .filter_map(|l| l.strip_prefix("name = \"")?.strip_suffix('"'))
        .filter(|n| *n != "sifrdb-fuzz")
        .collect();
    let seeds = seeds();
    let names: Vec<&str> = seeds.iter().map(|(t, _)| *t).collect();
    assert_eq!(bins, names);
    for (target, inputs) in seeds {
        assert!(inputs.iter().map(Vec::len).sum::<usize>() < 8192, "{target}: seeds too large");
        for (i, input) in inputs.iter().enumerate() {
            let path = dir.join("corpus").join(target).join(format!("seed-{i}"));
            assert_eq!(std::fs::read(&path).ok().as_ref(), Some(input), "{} is stale", path.display());
        }
    }
}

#[test]
#[ignore = "writes fuzz/corpus/"]
fn write_seeds() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");
    for (target, inputs) in seeds() {
        let d = dir.join(target);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for (i, input) in inputs.iter().enumerate() {
            std::fs::write(d.join(format!("seed-{i}")), input).unwrap();
        }
    }
}

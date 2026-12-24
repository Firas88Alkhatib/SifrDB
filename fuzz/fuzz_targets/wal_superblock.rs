//! `wal::superblock::decode` on an arbitrary page (with its CRC recomputed unless the mode byte's bit 0 is set): a
//! valid superblock re-encodes to the same page (bytes past the fields must be zero) and describes its own geometry's
//! layout, and `decide` over it agrees.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{Reader, crc, pages, superblock_crc};
use wal::superblock::{Decision, Found, decide, decode, layout, wal_region};

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    let raw = r.u8() & 1 != 0;
    let mut page = pages(&mut r, 1);
    if !raw {
        let c = superblock_crc(crc, &page);
        page[76..80].copy_from_slice(&c.to_le_bytes());
    }
    let found = decode(crc, &page);
    match found {
        Found::Blank => assert!(page.iter().all(|&b| b == 0)),
        Found::Valid(sb) => {
            let mut out = [0u8; 4096];
            sb.encode(crc, &mut out);
            assert_eq!(out[..], page[..], "re-encoded page differs");
            assert_eq!(decode(crc, &out), Found::Valid(sb));
            assert_eq!(wal_region(sb.geometry()), Some((sb.wal_start, sb.wal_blocks)));
            assert_eq!(layout(sb.geometry()), Some(sb.layout()));
            assert!(sb.wal_sectors() >= 1 && sb.core < sb.cores && sb.log_id != 0);
            assert_eq!(decide(&[(found, sb.geometry())]), Decision::Recover { seed: sb.seed });
        }
        Found::Invalid(_) => {
            let g = wal::superblock::Geometry { core: 0, cores: 1, block_size: 512, range_blocks: 1 << 20 };
            assert!(matches!(decide(&[(found, g)]), Decision::Refuse { core: 0, .. }));
        }
    }
});

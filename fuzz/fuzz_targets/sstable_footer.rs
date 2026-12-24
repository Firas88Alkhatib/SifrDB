//! `sstable::Footer::decode` and `parse` on an arbitrary page (CRC recomputed unless the mode byte's bit 0 is set):
//! the two agree, an accepted footer passes `validate`, describes parts inside the table, and re-encodes to the same
//! page.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sifrdb_fuzz::{PAGE, Reader, crc, fix_sst_footer, pages};
use sstable::Footer;

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    let raw = r.u8() & 1 != 0;
    let mut page = pages(&mut r, 1);
    if !raw {
        fix_sst_footer(crc, &mut page);
    }
    let parsed = Footer::parse(&page);
    let decoded = Footer::decode(crc, &page);
    if !raw || decoded.is_ok() {
        assert_eq!(decoded, parsed);
    }
    if let Ok(f) = parsed {
        assert_eq!(f.validate(), Ok(()));
        let end = u64::from(f.total_pages) * PAGE as u64;
        for h in [f.index, f.filter, f.handle()] {
            assert!(h.pages >= 1 && (h.range().end as u64) <= end, "{h:?} outside {} pages", f.total_pages);
        }
        assert!(f.data_pages >= f.data_blocks && f.index.page == f.data_pages);
        let mut out = [0u8; PAGE];
        f.encode(crc, &mut out);
        assert_eq!(Footer::decode(crc, &out), Ok(f));
        assert_eq!(out[..PAGE - 4], page[..PAGE - 4], "re-encoded footer differs");
    }
    assert!(Footer::parse(&page[..PAGE - 1]).is_err());
});

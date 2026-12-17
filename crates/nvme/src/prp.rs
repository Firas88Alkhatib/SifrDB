//! Data pointers as PRPs (NVMe Base 2.0, 4.1.1 "Physical Region Page Entry and List"; 4.1 figure "Common Command
//! Format", DPTR): how a transfer of `len` bytes over memory pages is described by PRP Entry 1 and PRP Entry 2.
//!
//! - A PRP entry is a 64-bit address; with CC.MPS = 0 the memory page size is 4 KiB. Only the first entry (PRP1)
//!   may have an offset into its page, and that offset must be dword aligned (bits 1:0 clear); every other entry
//!   points at the start of a page.
//! - The transfer touches `ceil((offset + len) / 4096)` pages. One page: PRP1 alone (PRP2 is reserved, 0). Two pages:
//!   PRP2 is the second page. More: PRP2 points at a **PRP list**, the addresses of pages 2.. in order, 8 bytes each,
//!   little-endian. A list that does not fit its page continues through a pointer in its last entry; this driver
//!   never chains: one list page of [`LIST_ENTRIES`] entries, so at most `1 + LIST_ENTRIES` pages per command.
//! - The list pointer itself may have an offset (qword aligned); the driver gives a whole page.
//!
//! Checked against QEMU's `nvme_map_prp` (hw/nvme/ctrl.c), which the property tests in `tests/prp.rs` re-implement as
//! an independent walker.

/// The memory page size (CC.MPS = 0).
pub const PAGE: u64 = 4096;
/// Entries of one PRP list page.
pub const LIST_ENTRIES: usize = (PAGE / 8) as usize;
/// Most pages one command may name without chaining lists: PRP1's page plus a full list.
pub const MAX_PAGES: usize = 1 + LIST_ENTRIES;

/// Why a data pointer could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrpError {
    /// A transfer of 0 bytes (every command that moves data moves at least one block).
    Empty,
    /// PRP1's offset is not dword aligned, or not inside the first page.
    Offset(u32),
    /// The number of page addresses given is not the number the transfer spans.
    Pages { needed: u64, given: usize },
    /// Page `index` does not start on a page boundary.
    PageMisaligned { index: usize, addr: u64 },
    /// More pages than one list can describe ([`MAX_PAGES`]).
    TooManyPages(u64),
    /// More than two pages and no list page (or one shorter than the entries it must hold).
    NoList,
    /// The list page's address is not qword aligned.
    ListMisaligned(u64),
}

/// The pages a transfer of `len` bytes starting `offset` bytes into its first page spans.
pub const fn pages_spanned(offset: u32, len: u64) -> u64 {
    (offset as u64 % PAGE + len).div_ceil(PAGE)
}

/// The data pointer of a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prps {
    pub prp1: u64,
    pub prp2: u64,
    /// Entries written to the PRP list (0 when the transfer spans at most two pages: no list is used).
    pub list_entries: usize,
}

/// Builds the data pointer of a transfer of `len` bytes that starts `offset` bytes into `pages[0]` and continues
/// through `pages[1..]` (each the physical address of a page start, in transfer order). `pages` must hold exactly
/// [`pages_spanned`] pages. With more than two, the list's entries are written to `list.1` (the list page's bytes,
/// little-endian entries from byte 0) and PRP2 is `list.0`, the list page's physical address; `list` is not touched
/// otherwise.
pub fn build(pages: &[u64], offset: u32, len: u64, list: Option<(u64, &mut [u8])>) -> Result<Prps, PrpError> {
    if len == 0 {
        return Err(PrpError::Empty);
    }
    if offset & 3 != 0 || u64::from(offset) >= PAGE {
        return Err(PrpError::Offset(offset));
    }
    let needed = pages_spanned(offset, len);
    if needed > MAX_PAGES as u64 {
        return Err(PrpError::TooManyPages(needed));
    }
    if needed != pages.len() as u64 {
        return Err(PrpError::Pages { needed, given: pages.len() });
    }
    if let Some((index, &addr)) = pages.iter().enumerate().find(|&(_, &a)| a % PAGE != 0) {
        return Err(PrpError::PageMisaligned { index, addr });
    }
    let prp1 = pages[0] + u64::from(offset);
    match pages.len() {
        1 => Ok(Prps { prp1, prp2: 0, list_entries: 0 }),
        2 => Ok(Prps { prp1, prp2: pages[1], list_entries: 0 }),
        n => {
            let Some((list_phys, bytes)) = list else { return Err(PrpError::NoList) };
            if list_phys % 8 != 0 {
                return Err(PrpError::ListMisaligned(list_phys));
            }
            let entries = n - 1;
            // The list must not cross out of its page (no chaining): from its offset to the page end.
            let room = ((PAGE - list_phys % PAGE) / 8) as usize;
            if bytes.len() < entries * 8 || room < entries {
                return Err(PrpError::NoList);
            }
            for (slot, &page) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(&pages[1..]) {
                *slot = page.to_le_bytes();
            }
            Ok(Prps { prp1, prp2: list_phys, list_entries: entries })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_page_uses_prp1_only() {
        assert_eq!(build(&[0x5000], 0, 512, None), Ok(Prps { prp1: 0x5000, prp2: 0, list_entries: 0 }));
        assert_eq!(build(&[0x5000], 0, 4096, None).map(|p| p.prp2), Ok(0));
        // With an offset, as long as the data stays in the page.
        assert_eq!(build(&[0x5000], 0x200, 0xE00, None).map(|p| p.prp1), Ok(0x5200));
    }

    #[test]
    fn two_pages_put_the_second_in_prp2() {
        assert_eq!(build(&[0x5000, 0x9000], 0, 8192, None), Ok(Prps { prp1: 0x5000, prp2: 0x9000, list_entries: 0 }));
        // 512 bytes that cross a page boundary span two pages.
        assert_eq!(build(&[0x5000, 0x9000], 0xF00, 512, None).map(|p| (p.prp1, p.prp2)), Ok((0x5F00, 0x9000)));
    }

    #[test]
    fn more_pages_use_a_list() {
        let mut list = [0xAAu8; 4096];
        let pages = [0x1000, 0x3000, 0x2000, 0x8000];
        let p = build(&pages, 0, 4 * 4096, Some((0x7000, &mut list))).unwrap();
        assert_eq!(p, Prps { prp1: 0x1000, prp2: 0x7000, list_entries: 3 });
        assert_eq!(u64::from_le_bytes(list[0..8].try_into().unwrap()), 0x3000);
        assert_eq!(u64::from_le_bytes(list[8..16].try_into().unwrap()), 0x2000);
        assert_eq!(u64::from_le_bytes(list[16..24].try_into().unwrap()), 0x8000);
        assert_eq!(list[24], 0xAA, "nothing past the entries is written");
        assert_eq!(build(&pages, 0, 4 * 4096, None), Err(PrpError::NoList));
    }

    #[test]
    fn the_largest_transfer_fills_one_list_page() {
        let pages: [u64; MAX_PAGES] = core::array::from_fn(|i| (i as u64 + 1) * PAGE);
        let mut list = [0u8; 4096];
        let p = build(&pages, 0, MAX_PAGES as u64 * PAGE, Some((0x100_0000, &mut list))).unwrap();
        assert_eq!(p.list_entries, LIST_ENTRIES);
        assert_eq!(u64::from_le_bytes(list[4088..].try_into().unwrap()), MAX_PAGES as u64 * PAGE);
        assert_eq!(
            build(&pages, 0, MAX_PAGES as u64 * PAGE + 1, None),
            Err(PrpError::TooManyPages(MAX_PAGES as u64 + 1))
        );
        // A list at an offset has less room before its page ends.
        let mut list = [0u8; 4096];
        assert_eq!(build(&pages, 0, MAX_PAGES as u64 * PAGE, Some((0x100_0008, &mut list))), Err(PrpError::NoList));
    }

    #[test]
    fn refusals() {
        assert_eq!(build(&[0x1000], 0, 0, None), Err(PrpError::Empty));
        assert_eq!(build(&[0x1000], 2, 4, None), Err(PrpError::Offset(2)), "PRP1 offset must be dword aligned");
        assert_eq!(build(&[0x1000], 4096, 4, None), Err(PrpError::Offset(4096)));
        assert_eq!(build(&[0x1000], 0, 4097, None), Err(PrpError::Pages { needed: 2, given: 1 }));
        assert_eq!(build(&[0x1000, 0x2000], 0, 4096, None), Err(PrpError::Pages { needed: 1, given: 2 }));
        assert_eq!(build(&[0x1000, 0x2200], 0, 8192, None), Err(PrpError::PageMisaligned { index: 1, addr: 0x2200 }));
        assert_eq!(build(&[0x1004], 0, 8, None), Err(PrpError::PageMisaligned { index: 0, addr: 0x1004 }));
        let mut list = [0u8; 4096];
        assert_eq!(
            build(&[0x1000, 0x2000, 0x3000], 0, 3 * 4096, Some((0x7004, &mut list))),
            Err(PrpError::ListMisaligned(0x7004))
        );
        assert_eq!(
            build(&[0x1000, 0x2000, 0x3000], 0, 3 * 4096, Some((0x7000, &mut list[..8]))),
            Err(PrpError::NoList)
        );
    }

    #[test]
    fn spanned_pages() {
        assert_eq!(pages_spanned(0, 1), 1);
        assert_eq!(pages_spanned(0, 4096), 1);
        assert_eq!(pages_spanned(0, 4097), 2);
        assert_eq!(pages_spanned(4092, 8), 2);
        assert_eq!(pages_spanned(4096, 1), 1, "an offset is taken modulo the page");
    }
}

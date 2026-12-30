//! Shared helpers of the fuzz targets (`fuzz_targets/*.rs`, run by `cargo xtask fuzz`): a byte reader, the compact
//! page encoding the page-based targets read, CRC fix-ups (a fuzzer cannot forge a CRC32C, so the targets that should
//! reach the structure checks behind one recompute it), the SSTable entry splitter of the differential target, and
//! the seed corpus generator (`write_seeds`).
//!
//! # Page images
//!
//! The on-disk decoders read whole 4 KiB pages that are mostly zeros (a block's entries at the front, its trailer at
//! the end). The page targets read them from a compact form: a page count byte, then per page a `u16` head length,
//! the head bytes (placed at the page's start), a `u16` tail length and the tail bytes (placed at its end); zeros in
//! between, and a missing page is all zeros. Small inputs then reach every part of a page, and a seed table of four
//! pages takes a few hundred bytes.

use std::collections::BTreeMap;

pub use crc32c::Crc32c;

/// The page size of the SSTable, the WAL's sectors (at most) and the superblock.
pub const PAGE: usize = 4096;

/// The CRC32C implementation: SSE4.2 when the CPU has it (the fuzzers spend much of their time in CRCs), else the
/// table version. Both compute the same function (`crates/crc32c` tests it).
pub fn crc() -> Crc32c {
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU running this process supports SSE4.2, checked just above, and the process never migrates
        // to a CPU without it.
        unsafe { Crc32c::sse42() }
    } else {
        Crc32c::SOFTWARE
    }
}

/// A cursor over fuzz bytes; reads past the end give zeros (so every input decodes to something).
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    pub fn u8(&mut self) -> u8 {
        let b = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }

    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }

    pub fn u64(&mut self) -> u64 {
        u64::from(self.u32()) | u64::from(self.u32()) << 32
    }

    /// Up to `n` bytes (fewer at the end of the input).
    pub fn bytes(&mut self, n: usize) -> &'a [u8] {
        let start = self.pos.min(self.data.len());
        let end = start.saturating_add(n).min(self.data.len());
        self.pos = self.pos.saturating_add(n);
        &self.data[start..end]
    }

    /// The rest of the input.
    pub fn rest(&mut self) -> &'a [u8] {
        self.bytes(usize::MAX)
    }
}

/// Decodes a page image (module docs) of `1 + count % max_pages` pages.
pub fn pages(r: &mut Reader<'_>, max_pages: usize) -> Vec<u8> {
    let n = 1 + usize::from(r.u8()) % max_pages;
    let mut image = vec![0u8; n * PAGE];
    for page in image.as_chunks_mut::<PAGE>().0 {
        if r.is_empty() {
            break;
        }
        let n = r_len(r);
        let head = r.bytes(n);
        page[..head.len()].copy_from_slice(head);
        let n = r_len(r);
        let tail = r.bytes(n);
        let tail = &tail[tail.len().saturating_sub(PAGE - head.len())..];
        page[PAGE - tail.len()..].copy_from_slice(tail);
    }
    image
}

/// A `u16` length, at most a page.
fn r_len(r: &mut Reader<'_>) -> usize {
    usize::from(r.u16()).min(PAGE)
}

/// The page image encoding of `image` (whole pages; `pages` with `max_pages >= image.len() / PAGE` decodes it): each
/// page split around its longest run of zeros.
pub fn encode_pages(image: &[u8]) -> Vec<u8> {
    assert!(image.len().is_multiple_of(PAGE) && !image.is_empty() && image.len() / PAGE <= 256);
    let mut out = vec![(image.len() / PAGE - 1) as u8];
    for page in image.as_chunks::<PAGE>().0 {
        let (start, len) = longest_zero_run(page);
        let (head, tail) = (&page[..start], &page[start + len..]);
        out.extend_from_slice(&(head.len() as u16).to_le_bytes());
        out.extend_from_slice(head);
        out.extend_from_slice(&(tail.len() as u16).to_le_bytes());
        out.extend_from_slice(tail);
    }
    out
}

/// `(start, len)` of the longest run of zero bytes (`(len, 0)` if there is none).
fn longest_zero_run(b: &[u8]) -> (usize, usize) {
    let (mut best, mut at) = ((b.len(), 0), None);
    for (i, &x) in b.iter().enumerate() {
        match (x, at) {
            (0, None) => at = Some(i),
            (0, Some(_)) => {}
            (_, Some(s)) => {
                if i - s > best.1 {
                    best = (s, i - s);
                }
                at = None;
            }
            (_, None) => {}
        }
    }
    if let Some(s) = at
        && b.len() - s > best.1
    {
        best = (s, b.len() - s);
    }
    best
}

/// The SSTable's seeded CRC (crate docs of `sstable`): CRC32C of the table id (8 bytes), the part's first page
/// (4 bytes), then `bytes`.
pub fn sst_crc(crc: Crc32c, table_id: u64, page: u32, bytes: &[u8]) -> u32 {
    let mut seed = [0u8; 12];
    seed[..8].copy_from_slice(&table_id.to_le_bytes());
    seed[8..].copy_from_slice(&page.to_le_bytes());
    crc.extend(crc.checksum(&seed), bytes)
}

/// Stores the seeded CRC of a block, index or filter (whole pages) in its last 4 bytes.
pub fn fix_sst_part(crc: Crc32c, table_id: u64, page: u32, part: &mut [u8]) {
    let body = part.len() - 4;
    let c = sst_crc(crc, table_id, page, &part[..body]);
    part[body..].copy_from_slice(&c.to_le_bytes());
}

/// Stores the footer CRC (unseeded, over bytes `0..4092`) in the last page of `image`.
pub fn fix_sst_footer(crc: Crc32c, image: &mut [u8]) {
    let page = image.len() - PAGE;
    let c = crc.checksum(&image[page..page + PAGE - 4]);
    image[page + PAGE - 4..page + PAGE].copy_from_slice(&c.to_le_bytes());
}

/// Recomputes every CRC of a table image that its structure lets us find: the footer's, then (if the footer parses
/// and its parts lie inside the image) the index's and the filter's, then every data block's the index names.
pub fn fix_sst_table(crc: Crc32c, image: &mut [u8]) {
    if image.is_empty() || !image.len().is_multiple_of(PAGE) {
        return;
    }
    fix_sst_footer(crc, image);
    let Ok(f) = sstable::Footer::parse(&image[image.len() - PAGE..]) else { return };
    let id = f.table_id;
    for h in [f.index, f.filter] {
        if let Some(part) = image.get_mut(h.range()) {
            fix_sst_part(crc, id, h.page, part);
        }
    }
    let Some(index_bytes) = image.get(f.index.range()) else { return };
    let Ok(index) = sstable::Index::parse(&f, index_bytes) else { return };
    let handles: Vec<_> = (0..index.len()).filter_map(|i| index.entry(i).ok().map(|(_, h)| h)).collect();
    for h in handles {
        if let Some(part) = image.get_mut(h.range()) {
            fix_sst_part(crc, id, h.page, part);
        }
    }
}

/// An SSTable entry's value: its bytes and its expiry if it has one, or `None`, a tombstone.
pub type Val = Option<(Vec<u8>, Option<u64>)>;

/// A borrowed [`Val`].
pub type ValRef<'a> = Option<(&'a [u8], Option<u64>)>;

/// `v`, owned. An expiry of 0 stands for none in [`sstable::Lookup`]; that the decoders never take a stored 0 for one
/// is `crates/sstable`'s own test.
pub fn owned(v: sstable::Lookup<'_>) -> Val {
    match v {
        sstable::Lookup::Value { data, expiry } => Some((data.to_vec(), (expiry != 0).then_some(expiry))),
        sstable::Lookup::Deleted => None,
    }
}

/// An SSTable's entries: key to value or tombstone.
pub type Entries = BTreeMap<Vec<u8>, Val>;

/// Splits fuzz bytes into entries: per entry, a byte of the previous key to keep (modulo its length plus one), a suffix
/// length byte (bit 7: a value has an expiry) and the suffix, then a value byte: 0 a tombstone, 1..=200 a value of that
/// many bytes read from the input, else a large value (one byte repeated, up to about 3 pages, so large-entry blocks
/// are cheap to reach); then the expiry if any (8 bytes; 0 is taken as 1). Duplicate keys keep the last value. At most
/// `max` entries.
pub fn split_entries(r: &mut Reader<'_>, max: usize) -> Entries {
    let mut out = Entries::new();
    let mut prev: Vec<u8> = Vec::new();
    while !r.is_empty() && out.len() < max {
        let keep = usize::from(r.u8()) % (prev.len() + 1);
        let n = r.u8();
        let (has_expiry, n) = (n & 0x80 != 0, usize::from(n & 0x7F) % 24);
        let mut key = prev[..keep].to_vec();
        key.extend_from_slice(r.bytes(n));
        let value = match r.u8() {
            0 => None,
            n @ 1..=200 => Some(r.bytes(usize::from(n) - 1).to_vec()),
            n => {
                let len = usize::from(r.u16()) % (3 * PAGE) + usize::from(n);
                Some(vec![n; len])
            }
        };
        let value = value.map(|v| (v, has_expiry.then(|| r.u64().max(1))));
        prev.clone_from(&key);
        out.insert(key, value);
    }
    out
}

/// The input bytes `split_entries` reads back as `entries` (each key written with no kept prefix).
pub fn join_entries(entries: &[(&[u8], ValRef<'_>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in entries {
        assert!(k.len() < 24);
        let expiry = v.and_then(|v| v.1);
        out.extend_from_slice(&[0, k.len() as u8 | if expiry.is_some() { 0x80 } else { 0 }]);
        out.extend_from_slice(k);
        match v {
            None => out.push(0),
            Some((v, _)) => {
                assert!(v.len() < 200);
                out.push(v.len() as u8 + 1);
                out.extend_from_slice(v);
            }
        }
        if let Some(e) = expiry {
            out.extend_from_slice(&e.to_le_bytes());
        }
    }
    out
}

/// The WAL's sector CRC (crate docs of `wal`): CRC32C of the log id, header bytes `0..28`, then the payload area.
pub fn wal_sector_crc(crc: Crc32c, log_id: u32, s: &[u8]) -> u32 {
    crc.extend(crc.extend(crc.checksum(&log_id.to_le_bytes()), &s[..28]), &s[32..])
}

/// The superblock CRC: CRC32C of bytes `0..76` and `80..4096`.
pub fn superblock_crc(crc: Crc32c, b: &[u8]) -> u32 {
    crc.extend(crc.checksum(&b[..76]), &b[80..PAGE])
}

#[cfg(test)]
mod tests;

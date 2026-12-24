//! CRC32C (Castagnoli: reflected polynomial `0x82F63B78`, initial value and final XOR `0xFFFFFFFF`), as used by
//! iSCSI (RFC 3720 B.4), ext4 and NVMe: a portable slicing-by-8 table version and the SSE4.2 `crc32` instruction.
//!
//! The crate cannot detect CPU features (no `std`, no CPUID access policy of its own), so the caller picks the
//! implementation: [`Crc32c::SOFTWARE`] always works, [`Crc32c::sse42`] is `unsafe` and requires a CPUID check
//! (CPUID.01H:ECX.SSE4_2\[bit 20\]). Both give identical results.
//!
//! Used by `crates/wal` (sector and record CRCs) and `crates/sstable` (block CRCs). `no_std`, no allocation; the only
//! `unsafe` is the `crc32` instruction (no memory access).

#![no_std]

#[cfg(test)]
extern crate std;

/// The reflected Castagnoli polynomial.
const POLY: u32 = 0x82F6_3B78;

/// Slicing-by-8 tables: `TABLES[0]` is the classic byte table, `TABLES[k][b]` is the CRC of byte `b` followed by `k`
/// zero bytes.
static TABLES: [[u32; 256]; 8] = tables();

const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            bit += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

/// Updates the raw (pre-inverted) CRC state with `data`, 8 bytes per step.
fn software(mut crc: u32, data: &[u8]) -> u32 {
    let t = &TABLES;
    let (words, rest) = data.as_chunks::<8>();
    for c in words {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(lo & 0xFF) as usize]
            ^ t[6][((lo >> 8) & 0xFF) as usize]
            ^ t[5][((lo >> 16) & 0xFF) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xFF) as usize]
            ^ t[2][((hi >> 8) & 0xFF) as usize]
            ^ t[1][((hi >> 16) & 0xFF) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in rest {
        crc = t[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// Updates the raw CRC state with the SSE4.2 `crc32` instruction, 8 bytes per step (one dependency chain; an
/// interleaved 3-stream version would be faster for large buffers, see the crate docs).
///
/// Inline assembly rather than `core::arch`'s `_mm_crc32_*`: those need `#[target_feature(enable = "sse4.2")]`, which
/// the kernel's soft-float target refuses (`x86_softfloat_sse`); `crc32` itself only uses general registers.
///
/// # Safety
///
/// The CPU supports SSE4.2 (else `crc32` raises `#UD`).
#[cfg(target_arch = "x86_64")]
unsafe fn sse42_raw(crc: u32, data: &[u8]) -> u32 {
    use core::arch::asm;
    let mut c = u64::from(crc);
    let (words, rest) = data.as_chunks::<8>();
    for w in words {
        let v = u64::from_le_bytes(*w);
        // SAFETY: the caller guarantees SSE4.2; `crc32` reads and writes only the named registers, touches no memory
        // and leaves the flags alone.
        unsafe {
            asm!("crc32 {c}, {v}", c = inout(reg) c, v = in(reg) v, options(pure, nomem, nostack, preserves_flags))
        };
    }
    // `crc32 r64` zero-extends its 32-bit result.
    let mut crc = c as u32;
    for &b in rest {
        // SAFETY: as above.
        unsafe {
            asm!(
                "crc32 {c:e}, {b}",
                c = inout(reg) crc,
                b = in(reg_byte) b,
                options(pure, nomem, nostack, preserves_flags),
            )
        };
    }
    crc
}

/// A CRC32C implementation, chosen once by the caller (module docs). `Copy` and one byte: store it in every user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crc32c {
    sse42: bool,
}

impl Crc32c {
    /// The portable table version (about 3 GB/s, a fifth of SSE4.2's).
    pub const SOFTWARE: Self = Self { sse42: false };

    /// The SSE4.2 `crc32` instruction.
    ///
    /// # Safety
    ///
    /// The CPU running every later call supports SSE4.2 (CPUID.01H:ECX bit 20 is set). The instruction raises `#UD`
    /// otherwise.
    #[cfg(target_arch = "x86_64")]
    pub const unsafe fn sse42() -> Self {
        Self { sse42: true }
    }

    /// Whether this is the SSE4.2 version.
    pub const fn is_sse42(self) -> bool {
        self.sse42
    }

    /// The CRC32C of `data`.
    #[inline]
    pub fn checksum(self, data: &[u8]) -> u32 {
        self.extend(0, data)
    }

    /// The CRC32C of `a ++ data`, given `crc` = the CRC32C of `a` (`extend(checksum(a), b) == checksum(a ++ b)`;
    /// `checksum(data) == extend(0, data)`).
    #[inline]
    pub fn extend(self, crc: u32, data: &[u8]) -> u32 {
        !self.raw(!crc, data)
    }

    #[inline]
    fn raw(self, state: u32, data: &[u8]) -> u32 {
        #[cfg(target_arch = "x86_64")]
        if self.sse42 {
            // SAFETY: `sse42` is only true when built by `Crc32c::sse42`, whose caller guaranteed the CPU supports
            // SSE4.2, all `sse42_raw` requires.
            return unsafe { sse42_raw(state, data) };
        }
        software(state, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bit-at-a-time reference, independent of the tables.
    fn bitwise(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            }
        }
        !c
    }

    fn impls() -> impl Iterator<Item = Crc32c> {
        let mut v = [Some(Crc32c::SOFTWARE), None];
        #[cfg(all(target_arch = "x86_64", not(miri)))]
        if std::is_x86_feature_detected!("sse4.2") {
            // SAFETY: just detected.
            v[1] = Some(unsafe { Crc32c::sse42() });
        }
        v.into_iter().flatten()
    }

    /// RFC 3720 B.4 (iSCSI) vectors, plus the "check" value of the CRC catalogue.
    #[test]
    fn known_vectors() {
        let inc: [u8; 32] = core::array::from_fn(|i| i as u8);
        let dec: [u8; 32] = core::array::from_fn(|i| 31 - i as u8);
        for crc in impls() {
            assert_eq!(crc.checksum(b"123456789"), 0xE306_9283, "{crc:?}");
            assert_eq!(crc.checksum(&[0u8; 32]), 0x8A91_36AA, "{crc:?}");
            assert_eq!(crc.checksum(&[0xFFu8; 32]), 0x62A8_AB43, "{crc:?}");
            assert_eq!(crc.checksum(&inc), 0x46DD_794E, "{crc:?}");
            assert_eq!(crc.checksum(&dec), 0x113F_DB5C, "{crc:?}");
            assert_eq!(crc.checksum(&[]), 0, "{crc:?}");
        }
    }

    #[test]
    fn matches_bitwise_reference_at_every_length_and_alignment() {
        let data: [u8; 80] = core::array::from_fn(|i| (i as u8).wrapping_mul(151).wrapping_add(7));
        for crc in impls() {
            for start in 0..9 {
                for end in start..data.len() {
                    let d = &data[start..end];
                    assert_eq!(crc.checksum(d), bitwise(d), "{crc:?} {start}..{end}");
                }
            }
        }
    }

    #[test]
    fn extend_concatenates() {
        let data = b"The quick brown fox jumps over the lazy dog, twice over.";
        for crc in impls() {
            for split in 0..=data.len() {
                let (a, b) = data.split_at(split);
                assert_eq!(crc.extend(crc.checksum(a), b), crc.checksum(data), "{crc:?} {split}");
            }
        }
    }
}
